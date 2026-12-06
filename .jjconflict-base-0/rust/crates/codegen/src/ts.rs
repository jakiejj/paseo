//! JSON Schema (as `schemars` 1 writes it) to TypeScript.
//!
//! Every method and topic schema is its own root with its own `$defs`. Types
//! are merged by name across roots. A name that stands for two different
//! types (several crates each have a `CreateParams`) is qualified everywhere
//! by the method that first uses each shape: `ScheduleCreateParams`,
//! `AgentCreateParams`, so names do not depend on registration order.
//!
//! Params are schemas of what the daemon accepts (serde's deserialize
//! contract); results and topic events of what it sends (serialize
//! contract), where a field is optional only if serde skips it. A Rust type
//! used both ways with different shapes keeps its name for the output shape
//! and gets an `Input` suffix for the params shape: `Agent` / `AgentInput`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};

/// Which way a root schema's values travel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    /// Params: sent by the client, read by the daemon.
    Input,
    /// Results, snapshots and deltas: sent by the daemon.
    Output,
}

/// One root schema and the global names of its local definitions.
pub struct Scope {
    dir: Dir,
    defs: Map<String, Value>,
    /// The root's own local name when it is emitted as a named type.
    root: Option<String>,
    /// Qualifier for conflicting names: the method in PascalCase (`AgentCreate`).
    qualifier: String,
    /// Name for the root when its own name is ambiguous (`AgentCreateParams`).
    role_name: String,
    /// Local name to shape fingerprint.
    shapes: Vec<(String, String)>,
    names: HashMap<String, String>,
}

/// Collects named types from many root schemas; call [`Types::finish`]
/// after the last [`Types::add`].
#[derive(Default)]
pub struct Types {
    scopes: Vec<Scope>,
    /// Global name to its body and the scope it is rendered in.
    named: BTreeMap<String, (usize, Value)>,
    /// Same name, different shapes, as `Name -> Qualified` lines.
    pub conflicts: Vec<String>,
}

/// A reference into [`Types`]: render with [`Types::expr`].
#[derive(Clone, Copy)]
pub struct Slot(Option<usize>);

/// `agent.timeline.page` -> `AgentTimelinePage`.
pub fn pascal(name: &str) -> String {
    name.split(['.', '_'])
        .map(|seg| {
            let mut c = seg.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

impl Types {
    /// Add a root schema used as `role` (`Params`, `Result`, …) of method or
    /// topic `owner`, travelling `dir`. `Value::Null` (no schema declared)
    /// renders as `unknown`.
    pub fn add(&mut self, root: &Value, owner: &str, role: &str, dir: Dir) -> Slot {
        let Some(obj) = root.as_object() else {
            return Slot(None);
        };
        let mut defs = Map::new();
        for key in ["$defs", "definitions"] {
            if let Some(Value::Object(d)) = obj.get(key) {
                defs.extend(d.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        let mut body = obj.clone();
        for key in ["$defs", "definitions", "$schema", "title"] {
            body.remove(key);
        }
        let title = obj.get("title").and_then(Value::as_str).map(ident);
        let root_name = title.filter(|t| nameable(&body) && !defs.contains_key(t));
        match &root_name {
            Some(name) => {
                defs.insert(name.clone(), Value::Object(body));
            }
            None => {
                defs.insert(INLINE_ROOT.into(), Value::Object(body));
            }
        }
        let qualifier = pascal(owner);
        let mut scope = Scope {
            dir,
            defs,
            root: root_name,
            role_name: format!("{qualifier}{role}"),
            qualifier,
            shapes: Vec::new(),
            names: HashMap::new(),
        };
        for (local, def) in &scope.defs {
            if local != INLINE_ROOT {
                let fp = fingerprint(def, &scope, &mut vec![local.clone()]).to_string();
                scope.shapes.push((local.clone(), fp));
            }
        }
        self.scopes.push(scope);
        Slot(Some(self.scopes.len() - 1))
    }

    /// Give every definition its global name.
    pub fn finish(&mut self) {
        // Distinct shapes per local name, in first-use order: those sent by
        // the daemon, and those only ever accepted from the client.
        let mut outputs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for scope in self.scopes.iter().filter(|s| s.dir == Dir::Output) {
            for (local, fp) in &scope.shapes {
                let v = outputs.entry(local.clone()).or_default();
                if !v.contains(fp) {
                    v.push(fp.clone());
                }
            }
        }
        let mut inputs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for scope in self.scopes.iter().filter(|s| s.dir == Dir::Input) {
            for (local, fp) in &scope.shapes {
                let sent = outputs.get(local).is_some_and(|v| v.contains(fp));
                let v = inputs.entry(local.clone()).or_default();
                if !sent && !v.contains(fp) {
                    v.push(fp.clone());
                }
            }
        }
        let mut by_shape: HashMap<(String, String), String> = HashMap::new();
        for idx in 0..self.scopes.len() {
            for (local, fp) in self.scopes[idx].shapes.clone() {
                let key = (local.clone(), fp);
                let global = match by_shape.get(&key) {
                    Some(g) => g.clone(),
                    None => {
                        let scope = &self.scopes[idx];
                        let base = ident(&local);
                        let sent = outputs.get(&local).map_or(0, Vec::len);
                        // An input shape that differs from what the daemon
                        // sends under the same name.
                        let input_variant = scope.dir == Dir::Input
                            && sent > 0
                            && !outputs[&local].contains(&key.1);
                        let same_dir = match scope.dir {
                            Dir::Output => sent,
                            Dir::Input => inputs.get(&local).map_or(0, Vec::len),
                        };
                        let ambiguous = same_dir > 1;
                        let wanted = if !ambiguous {
                            base.clone()
                        } else if scope.root.as_deref() == Some(local.as_str()) {
                            scope.role_name.clone()
                        } else {
                            format!("{}{base}", scope.qualifier)
                        };
                        let wanted = if input_variant {
                            format!("{wanted}Input")
                        } else {
                            wanted
                        };
                        let mut g = wanted.clone();
                        let mut n = 2;
                        while self.named.contains_key(&g) {
                            g = format!("{wanted}{n}");
                            n += 1;
                        }
                        if ambiguous {
                            self.conflicts.push(format!("{base} -> {g}"));
                        }
                        self.named
                            .insert(g.clone(), (idx, scope.defs[&local].clone()));
                        by_shape.insert(key, g.clone());
                        g
                    }
                };
                self.scopes[idx].names.insert(local, global);
            }
        }
    }

    /// TypeScript for a slot, naming types as `{prefix}Name`.
    pub fn expr(&self, slot: Slot, prefix: &str) -> String {
        let Some(idx) = slot.0 else {
            return "unknown".into();
        };
        let scope = &self.scopes[idx];
        match &scope.root {
            Some(local) => format!("{prefix}{}", scope.names[local]),
            None => Render { scope, prefix }.expr(&scope.defs[INLINE_ROOT], 0),
        }
    }

    /// Every named type, sorted by name.
    pub fn types_file(&self) -> String {
        let mut out = String::new();
        for (name, (idx, def)) in &self.named {
            let r = Render {
                scope: &self.scopes[*idx],
                prefix: "",
            };
            out.push('\n');
            out.push_str(&jsdoc(def, 0));
            let plain = def.as_object().filter(|d| {
                d.contains_key("properties")
                    && ["anyOf", "oneOf", "allOf", "enum", "const"]
                        .iter()
                        .all(|k| !d.contains_key(*k))
                    && d.get("type").is_none_or(|t| t.as_str() == Some("object"))
            });
            if let Some(d) = plain {
                out.push_str(&format!("export interface {name} {}\n", r.object(d, 0)));
            } else {
                out.push_str(&format!(
                    "export type {name} {};\n",
                    after("=", &r.expr(def, 0))
                ));
            }
        }
        out
    }
}

const INLINE_ROOT: &str = "\0root";

/// Separates a union member's doc comment from its type until the union is laid out.
const DOC_END: char = '\u{1}';

/// `= T` / `: T`, without a trailing space before a multi-line union.
pub fn after(sep: &str, e: &str) -> String {
    if e.starts_with('\n') {
        format!("{sep}{e}")
    } else {
        format!("{sep} {e}")
    }
}

/// Whether a root deserves a name of its own: objects and unions, not arrays,
/// scalars or untyped (`Value`) schemas.
fn nameable(body: &Map<String, Value>) -> bool {
    body.get("type").and_then(Value::as_str) == Some("object")
        || ["properties", "oneOf", "anyOf", "allOf", "enum"]
            .iter()
            .any(|k| body.contains_key(*k))
}

/// A valid TypeScript identifier for a schema title (`Page_for_Agent`).
pub fn ident(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn ref_name(r: &str) -> Option<&str> {
    r.strip_prefix("#/$defs/")
        .or_else(|| r.strip_prefix("#/definitions/"))
}

/// The schema with every local `$ref` expanded (recursion cut by name), so
/// two same-named defs compare by their whole shape.
fn fingerprint(v: &Value, scope: &Scope, stack: &mut Vec<String>) -> Value {
    match v {
        Value::Object(o) => {
            if let Some(r) = o.get("$ref").and_then(Value::as_str) {
                let local = if r == "#" {
                    scope.root.clone()
                } else {
                    ref_name(r).map(str::to_string)
                };
                if let Some(local) = local {
                    if stack.contains(&local) {
                        return serde_json::json!({ "$rec": local });
                    }
                    let Some(def) = scope.defs.get(&local) else {
                        return serde_json::json!({ "$missing": local });
                    };
                    stack.push(local.clone());
                    let inner = fingerprint(def, scope, stack);
                    stack.pop();
                    return serde_json::json!({ "$ref": local, "def": inner });
                }
            }
            Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), fingerprint(v, scope, stack)))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(|v| fingerprint(v, scope, stack)).collect()),
        other => other.clone(),
    }
}

fn pad(level: usize) -> String {
    "  ".repeat(level)
}

/// `/** … */` from a schema's `description`, at `level`.
pub fn jsdoc(v: &Value, level: usize) -> String {
    match v.get("description").and_then(Value::as_str) {
        Some(d) => doc_comment(d, level),
        None => String::new(),
    }
}

pub fn doc_comment(text: &str, level: usize) -> String {
    let text = text.trim().replace("*/", "*\\/");
    if text.is_empty() {
        return String::new();
    }
    let p = pad(level);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() == 1 {
        return format!("{p}/** {} */\n", lines[0]);
    }
    let mut out = format!("{p}/**\n");
    for l in lines {
        let l = l.trim_end();
        if l.is_empty() {
            out.push_str(&format!("{p} *\n"));
        } else {
            out.push_str(&format!("{p} * {l}\n"));
        }
    }
    out.push_str(&format!("{p} */\n"));
    out
}

fn prop_key(k: &str) -> String {
    let ok = k
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if ok {
        k.into()
    } else {
        Value::String(k.into()).to_string()
    }
}

fn literal(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => v.to_string(),
        _ => "unknown".into(),
    }
}

struct Render<'a> {
    scope: &'a Scope,
    prefix: &'a str,
}

impl Render<'_> {
    fn reference(&self, r: &str) -> String {
        let local = if r == "#" {
            self.scope.root.as_deref()
        } else {
            ref_name(r)
        };
        match local.and_then(|l| self.scope.names.get(l)) {
            Some(g) => format!("{}{g}", self.prefix),
            None => "unknown".into(),
        }
    }

    fn expr(&self, v: &Value, level: usize) -> String {
        let o = match v {
            Value::Bool(true) => return "unknown".into(),
            Value::Bool(false) => return "never".into(),
            Value::Object(o) => o,
            _ => return "unknown".into(),
        };
        if let Some(r) = o.get("$ref").and_then(Value::as_str) {
            return self.reference(r);
        }
        if let Some(c) = o.get("const") {
            return literal(c);
        }
        if let Some(Value::Array(vals)) = o.get("enum") {
            let parts: Vec<String> = vals.iter().map(literal).collect();
            return self.union(parts, level);
        }
        let mut parts: Vec<String> = Vec::new();
        // The schema's own type, minus the combinators handled below.
        let own = match o.get("type") {
            Some(Value::String(t)) => Some(self.typed(t, o, level)),
            Some(Value::Array(ts)) => {
                let each: Vec<String> = ts
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|t| self.typed(t, o, level))
                    .collect();
                Some(self.union(each, level))
            }
            None if o.contains_key("properties") => Some(self.object(o, level)),
            _ => None,
        };
        if let Some(own) = own {
            parts.push(own);
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(Value::Array(vs)) = o.get(key) {
                let each = vs.iter().map(|s| self.member(s, level)).collect();
                parts.push(self.union(each, level));
            }
        }
        if let Some(Value::Array(vs)) = o.get("allOf") {
            parts.extend(vs.iter().map(|s| self.expr(s, level)));
        }
        match parts.len() {
            0 => "unknown".into(),
            1 => parts.remove(0),
            _ => parts.into_iter().map(paren).collect::<Vec<_>>().join(" & "),
        }
    }

    /// A union member, with its description as a leading comment.
    fn member(&self, v: &Value, level: usize) -> String {
        let e = self.expr(v, level + 1);
        let doc = jsdoc(v, level + 1);
        if doc.is_empty() || v.get("$ref").is_some() {
            e
        } else {
            format!("{doc}{DOC_END}{e}")
        }
    }

    fn union(&self, mut parts: Vec<String>, level: usize) -> String {
        let mut seen = HashSet::new();
        parts.retain(|p| seen.insert(p.clone()));
        match parts.len() {
            0 => "never".into(),
            1 => {
                let m = parts.remove(0);
                match m.split_once(DOC_END) {
                    Some((_, e)) => e.to_string(),
                    None => m,
                }
            }
            _ => {
                let one_line = parts.join(" | ");
                if one_line.len() <= 80 && !one_line.contains('\n') {
                    one_line
                } else {
                    // Each member on its own line, its doc comment above it.
                    let p = pad(level + 1);
                    parts
                        .iter()
                        .map(|m| match m.split_once(DOC_END) {
                            Some((doc, e)) => format!("\n{}\n{p}| {e}", doc.trim_end()),
                            None => format!("\n{p}| {m}"),
                        })
                        .collect::<String>()
                }
            }
        }
    }

    fn typed(&self, t: &str, o: &Map<String, Value>, level: usize) -> String {
        match t {
            "string" => "string".into(),
            "integer" | "number" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => self.array(o, level),
            "object" => self.object(o, level),
            _ => "unknown".into(),
        }
    }

    fn array(&self, o: &Map<String, Value>, level: usize) -> String {
        if let Some(Value::Array(items)) = o.get("prefixItems") {
            let each: Vec<String> = items.iter().map(|s| self.expr(s, level)).collect();
            return format!("[{}]", each.join(", "));
        }
        let item = match o.get("items") {
            Some(s) => self.expr(s, level),
            None => "unknown".into(),
        };
        let simple = item
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        if simple {
            format!("{item}[]")
        } else {
            format!("Array<{}>", item.trim_start())
        }
    }

    fn object(&self, o: &Map<String, Value>, level: usize) -> String {
        let props = o.get("properties").and_then(Value::as_object);
        let extra = o
            .get("additionalProperties")
            .or_else(|| {
                o.get("patternProperties")
                    .and_then(Value::as_object)
                    .and_then(|p| p.values().next())
            })
            .filter(|v| **v != Value::Bool(false));
        let props = match props {
            Some(p) if !p.is_empty() => p,
            _ => {
                let value = match (extra, o.get("additionalProperties")) {
                    (Some(e), _) => self.expr(e, level),
                    (None, Some(Value::Bool(false))) => "never".into(),
                    (None, _) => "unknown".into(),
                };
                return format!("Record<string, {value}>");
            }
        };
        let required: HashSet<&str> = o
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let inner = pad(level + 1);
        let mut out = String::from("{\n");
        for (k, s) in props {
            out.push_str(&jsdoc(s, level + 1));
            let req = required.contains(k.as_str());
            let opt = if req { "" } else { "?" };
            // The daemon leaves an optional field out (`skip_serializing_if`)
            // rather than sending `null`.
            let ty = if !req && self.scope.dir == Dir::Output {
                self.expr(&without_null(s), level + 1)
            } else {
                self.expr(s, level + 1)
            };
            out.push_str(&format!(
                "{inner}{}{opt}{};\n",
                prop_key(k),
                after(":", &ty)
            ));
        }
        if extra.is_some() {
            out.push_str(&format!("{inner}[key: string]: unknown;\n"));
        }
        out.push_str(&pad(level));
        out.push('}');
        out
    }
}

/// `s` without its `null` alternative: `type: ["string", "null"]` becomes
/// `type: "string"`; `null` leaves `enum`, and a `{ "type": "null" }`
/// member leaves `anyOf` / `oneOf`.
fn without_null(s: &Value) -> Value {
    let Some(o) = s.as_object() else {
        return s.clone();
    };
    let is_null = |v: &Value| {
        v.get("type").and_then(Value::as_str) == Some("null")
            || v.get("const").is_some_and(Value::is_null)
    };
    let mut o = o.clone();
    if let Some(Value::Array(ts)) = o.get("type") {
        let mut ts: Vec<Value> = ts
            .iter()
            .filter(|t| t.as_str() != Some("null"))
            .cloned()
            .collect();
        match ts.len() {
            0 => {}
            1 => {
                o.insert("type".into(), ts.remove(0));
            }
            _ => {
                o.insert("type".into(), Value::Array(ts));
            }
        }
    }
    if let Some(Value::Array(vs)) = o.get("enum") {
        let kept: Vec<Value> = vs.iter().filter(|v| !v.is_null()).cloned().collect();
        o.insert("enum".into(), Value::Array(kept));
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(vs)) = o.get(key) {
            let kept: Vec<Value> = vs.iter().filter(|v| !is_null(v)).cloned().collect();
            if !kept.is_empty() {
                o.insert(key.into(), Value::Array(kept));
            }
        }
    }
    Value::Object(o)
}

/// Wrap a multi-member union so it can sit inside `&`.
fn paren(s: String) -> String {
    if s.contains(" | ") || s.starts_with('\n') || s.contains(" & ") {
        format!("({s})")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root(title: &str, props: Value, required: &[&str]) -> Value {
        json!({ "title": title, "type": "object", "properties": props, "required": required })
    }

    #[test]
    fn output_shape_keeps_the_name_and_input_gets_a_suffix() {
        let mut t = Types::default();
        // As the daemon sends it: `model` skipped when none, `tags` always sent.
        let out = root(
            "Foo",
            json!({ "model": { "type": ["string", "null"] }, "tags": { "type": "array", "items": { "type": "string" } } }),
            &["tags"],
        );
        // As it accepts it: both optional.
        let inp = root(
            "Foo",
            json!({ "model": { "type": ["string", "null"] }, "tags": { "type": "array", "items": { "type": "string" } } }),
            &[],
        );
        let p = t.add(&inp, "foo.set", "Params", Dir::Input);
        let r = t.add(&out, "foo.get", "Result", Dir::Output);
        t.finish();
        assert_eq!(t.expr(r, "T."), "T.Foo");
        assert_eq!(t.expr(p, "T."), "T.FooInput");
        assert!(t.conflicts.is_empty(), "{:?}", t.conflicts);
        let file = t.types_file();
        assert!(
            file.contains("export interface Foo {\n  model?: string;\n  tags: string[];\n}"),
            "{file}"
        );
        assert!(
            file.contains(
                "export interface FooInput {\n  model?: string | null;\n  tags?: string[];\n}"
            ),
            "{file}"
        );
    }

    #[test]
    fn same_shape_both_ways_is_one_type() {
        let mut t = Types::default();
        let s = root("Bar", json!({ "id": { "type": "string" } }), &["id"]);
        let p = t.add(&s, "bar.set", "Params", Dir::Input);
        let r = t.add(&s, "bar.get", "Result", Dir::Output);
        t.finish();
        assert_eq!(t.expr(p, ""), "Bar");
        assert_eq!(t.expr(r, ""), "Bar");
    }

    #[test]
    fn optional_output_refs_drop_null() {
        let mut t = Types::default();
        let s = json!({
            "title": "Baz",
            "type": "object",
            "properties": { "e": { "anyOf": [{ "$ref": "#/$defs/E" }, { "type": "null" }] } },
            "$defs": { "E": { "type": "string", "enum": ["a", "b"] } }
        });
        t.add(&s, "baz.get", "Result", Dir::Output);
        t.finish();
        assert!(t.types_file().contains("  e?: E;\n"), "{}", t.types_file());
    }
}
