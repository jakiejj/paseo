//! Port of `tool-call-detail-parser.ts` with the zod schemas it uses from
//! `tool-call-detail-primitives.ts`: the structured detail a Claude tool call shows. Zod's
//! parse rules are kept where they decide the result: a field that is present but of the
//! wrong type fails its whole branch, `null` passes only a `nullable` schema, and a
//! transform that yields `undefined` leaves the field out.

mod primitives;
pub(crate) mod utils;

use serde_json::{Map, Value, json};

use primitives::nullable;
use utils::js_trim;

/// The tool detail kinds `ToolCallDetail` carries for Claude tools.
#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    Shell {
        command: String,
        cwd: Option<String>,
        output: Option<String>,
        exit_code: Option<f64>,
    },
    Read {
        file_path: String,
        content: Option<String>,
        offset: Option<f64>,
        limit: Option<f64>,
    },
    Edit {
        file_path: String,
        old_string: Option<String>,
        new_string: Option<String>,
        unified_diff: Option<String>,
    },
    Write {
        file_path: String,
        content: Option<String>,
    },
    Search {
        query: String,
        tool_name: Option<&'static str>,
        fields: SearchFields,
    },
    Fetch {
        url: String,
        prompt: Option<String>,
        result: Option<String>,
        code: Option<f64>,
        code_text: Option<String>,
        bytes: Option<f64>,
        duration_ms: Option<f64>,
    },
    PlainText {
        label: String,
        icon: Option<&'static str>,
        text: Option<String>,
    },
    /// An `ExitPlanMode` proposal's plan (`tool-call-mapper.ts`), not a derived detail.
    Plan {
        text: String,
    },
    Unknown {
        input: Value,
        output: Value,
    },
}

/// The output-derived fields of a search detail (`buildSearchToolDetailOutputFields`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchFields {
    pub content: Option<String>,
    pub file_paths: Option<Vec<String>>,
    pub num_files: Option<f64>,
    pub num_matches: Option<f64>,
    pub mode: Option<String>,
    pub duration_ms: Option<f64>,
    pub truncated: Option<bool>,
    pub web_results: Option<Vec<Value>>,
    pub annotations: Option<Vec<String>>,
    pub duration_seconds: Option<f64>,
}

/// A JS number as JSON: integers print without a fraction.
pub(crate) fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 && !(n == 0.0 && n.is_sign_negative())
    {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

impl Detail {
    /// The `ToolCallDetail` object the worker's `ToolCallTimelineItem` carries.
    pub fn to_value(&self) -> Value {
        match self {
            Detail::Shell {
                command,
                cwd,
                output,
                exit_code,
            } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("shell"));
                o.insert("command".into(), json!(command));
                insert_opt(&mut o, "cwd", cwd.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "output", output.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "exitCode", exit_code.map(js_number));
                Value::Object(o)
            }
            Detail::Read {
                file_path,
                content,
                offset,
                limit,
            } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("read"));
                o.insert("filePath".into(), json!(file_path));
                insert_opt(&mut o, "content", content.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "offset", offset.map(js_number));
                insert_opt(&mut o, "limit", limit.map(js_number));
                Value::Object(o)
            }
            Detail::Edit {
                file_path,
                old_string,
                new_string,
                unified_diff,
            } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("edit"));
                o.insert("filePath".into(), json!(file_path));
                insert_opt(&mut o, "oldString", old_string.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "newString", new_string.as_ref().map(|s| json!(s)));
                insert_opt(
                    &mut o,
                    "unifiedDiff",
                    unified_diff.as_ref().map(|s| json!(s)),
                );
                Value::Object(o)
            }
            Detail::Write { file_path, content } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("write"));
                o.insert("filePath".into(), json!(file_path));
                insert_opt(&mut o, "content", content.as_ref().map(|s| json!(s)));
                Value::Object(o)
            }
            Detail::Search {
                query,
                tool_name,
                fields,
            } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("search"));
                o.insert("query".into(), json!(query));
                insert_opt(&mut o, "toolName", tool_name.map(|s| json!(s)));
                insert_opt(&mut o, "content", fields.content.as_ref().map(|s| json!(s)));
                insert_opt(
                    &mut o,
                    "filePaths",
                    fields.file_paths.as_ref().map(|v| json!(v)),
                );
                insert_opt(&mut o, "numFiles", fields.num_files.map(js_number));
                insert_opt(&mut o, "numMatches", fields.num_matches.map(js_number));
                insert_opt(&mut o, "mode", fields.mode.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "durationMs", fields.duration_ms.map(js_number));
                insert_opt(&mut o, "truncated", fields.truncated.map(|b| json!(b)));
                insert_opt(
                    &mut o,
                    "webResults",
                    fields.web_results.as_ref().map(|v| json!(v)),
                );
                insert_opt(
                    &mut o,
                    "annotations",
                    fields.annotations.as_ref().map(|v| json!(v)),
                );
                insert_opt(
                    &mut o,
                    "durationSeconds",
                    fields.duration_seconds.map(js_number),
                );
                Value::Object(o)
            }
            Detail::Fetch {
                url,
                prompt,
                result,
                code,
                code_text,
                bytes,
                duration_ms,
            } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("fetch"));
                o.insert("url".into(), json!(url));
                insert_opt(&mut o, "prompt", prompt.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "result", result.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "code", code.map(js_number));
                insert_opt(&mut o, "codeText", code_text.as_ref().map(|s| json!(s)));
                insert_opt(&mut o, "bytes", bytes.map(js_number));
                insert_opt(&mut o, "durationMs", duration_ms.map(js_number));
                Value::Object(o)
            }
            Detail::PlainText { label, icon, text } => {
                let mut o = Map::new();
                o.insert("type".into(), json!("plain_text"));
                o.insert("label".into(), json!(label));
                insert_opt(&mut o, "icon", icon.map(|s| json!(s)));
                insert_opt(&mut o, "text", text.as_ref().map(|s| json!(s)));
                Value::Object(o)
            }
            Detail::Plan { text } => json!({"type": "plan", "text": text}),
            Detail::Unknown { input, output } => {
                json!({"type": "unknown", "input": input, "output": output})
            }
        }
    }

    /// Take the strings, arrays and free values of `v`, this detail's `to_value` after a size
    /// cut. Numbers, flags and fixed names are never cut.
    pub fn replace_values(&mut self, v: &Value) {
        let text = |field: &mut String, key: &str| {
            if let Some(s) = v[key].as_str() {
                *field = s.into();
            }
        };
        let maybe = |field: &mut Option<String>, key: &str| {
            if let Some(s) = v[key].as_str() {
                *field = Some(s.into());
            }
        };
        let list = |field: &mut Option<Vec<String>>, key: &str| {
            if let Some(items) = v[key].as_array() {
                let strings = items.iter().filter_map(Value::as_str);
                *field = Some(strings.map(String::from).collect());
            }
        };
        match self {
            Detail::Shell {
                command,
                cwd,
                output,
                ..
            } => {
                text(command, "command");
                maybe(cwd, "cwd");
                maybe(output, "output");
            }
            Detail::Read {
                file_path, content, ..
            }
            | Detail::Write { file_path, content } => {
                text(file_path, "filePath");
                maybe(content, "content");
            }
            Detail::Edit {
                file_path,
                old_string,
                new_string,
                unified_diff,
            } => {
                text(file_path, "filePath");
                maybe(old_string, "oldString");
                maybe(new_string, "newString");
                maybe(unified_diff, "unifiedDiff");
            }
            Detail::Search { query, fields, .. } => {
                text(query, "query");
                maybe(&mut fields.content, "content");
                list(&mut fields.file_paths, "filePaths");
                list(&mut fields.annotations, "annotations");
                if let Some(results) = v["webResults"].as_array() {
                    fields.web_results = Some(results.clone());
                }
            }
            Detail::Fetch {
                url,
                prompt,
                result,
                code_text,
                ..
            } => {
                text(url, "url");
                maybe(prompt, "prompt");
                maybe(result, "result");
                maybe(code_text, "codeText");
            }
            Detail::PlainText {
                label, text: body, ..
            } => {
                text(label, "label");
                maybe(body, "text");
            }
            Detail::Plan { text: body } => text(body, "text"),
            Detail::Unknown { input, output } => {
                *input = v["input"].clone();
                *output = v["output"].clone();
            }
        }
    }
}

fn insert_opt(o: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        o.insert(key.into(), value);
    }
}

/// The tool-name → detail branch table of `ClaudeToolDetailPass2Schema`, plus the speak branch.
/// `Ok(detail)` when the branch's schemas accept the envelope, `Err(())` when they do not.
fn branch(name: &str, input: &Value, output: &Value) -> Result<Option<Detail>, ()> {
    use primitives as p;
    match name {
        "Bash" | "bash" | "shell" | "exec_command" => {
            let i = nullable(input, p::shell_input)?;
            let o = nullable(output, p::shell_output)?;
            Ok(p::to_shell(i, o))
        }
        "Read" | "read" | "read_file" | "view_file" => {
            let i = nullable(input, p::read_input)?;
            let o = p::read_output(output);
            Ok(p::to_read(i, o))
        }
        "Write" | "write" | "write_file" | "create_file" => {
            let i = nullable(input, p::write_input)?;
            let o = nullable(output, p::write_output)?;
            Ok(p::to_write(i, o))
        }
        "Edit" | "MultiEdit" | "multi_edit" | "edit" | "apply_patch" | "apply_diff"
        | "str_replace_editor" => {
            let i = nullable(input, p::edit_input)?;
            let o = nullable(output, p::edit_output)?;
            Ok(p::to_edit(i, o))
        }
        "WebSearch" | "web_search" => {
            let i = nullable(input, p::search_input)?;
            let o = nullable(output, p::web_search_output)?;
            Ok(p::to_search(i, o, Some("web_search")))
        }
        "search" => {
            let i = nullable(input, p::search_input)?;
            Ok(p::to_search(i, None, Some("search")))
        }
        "Grep" | "grep" => {
            let i = nullable(input, p::search_input)?;
            let o = nullable(output, p::claude_grep_output)?;
            Ok(p::to_search(i, o, Some("grep")))
        }
        "Glob" | "glob" => {
            let i = nullable(input, p::search_input)?;
            let o = nullable(output, p::glob_output)?;
            Ok(p::to_search(i, o, Some("glob")))
        }
        "WebFetch" | "web_fetch" | "WebFetchTool" | "web_fetch_tool" | "webfetch" => {
            let i = nullable(input, p::fetch_input)?;
            let o = nullable(output, p::fetch_output)?;
            Ok(p::to_fetch(i, o))
        }
        "Skill" => {
            let i = nullable(input, p::skill_input)?;
            let o = nullable(output, p::skill_output)?;
            Ok(p::to_skill(i, o))
        }
        "speak" => {
            // A null or blank input has no text to show, so the branch yields no detail.
            let text = nullable(input, p::speak_input)?.unwrap_or_default();
            Ok((!text.is_empty()).then(|| Detail::Unknown {
                input: json!(text),
                output: Value::Null,
            }))
        }
        _ => Err(()),
    }
}

/// Port of `parseKnownToolDetail`: the branch's detail for the envelope. While the arguments
/// are still streaming (input null), a known tool keeps its kind from its first state.
fn known(name: &str, input: &Value, output: &Value) -> Option<Detail> {
    if let Ok(Some(detail)) = branch(name, input, output) {
        return Some(detail);
    }
    if input.is_null() || !output.is_null() {
        return None;
    }
    branch(name, &Value::Null, output).ok().flatten()
}

/// Port of `deriveClaudeToolDetail`. `input`, `output` and `tool_use_result` are the JS
/// values, where `undefined` reads as `null` everywhere this function looks.
pub fn derive_detail(name: &str, input: &Value, output: &Value, tool_use_result: &Value) -> Detail {
    if name == "AskUserQuestion"
        && let Some(detail) = question_detail(tool_use_result)
    {
        return detail;
    }
    let structured_web = if name == "WebSearch" || name == "web_search" {
        primitives::web_search_output(tool_use_result).ok()
    } else {
        None
    };
    let input = input.clone();
    let output = match structured_web {
        Some(parsed) => Value::Object(parsed),
        None => output.clone(),
    };
    if name.is_empty() {
        return Detail::Unknown { input, output };
    }
    if let Some(detail) = known(name, &input, &output) {
        return detail;
    }
    Detail::Unknown { input, output }
}

/// Port of `deriveClaudeQuestionDetail`: the answered questions of AskUserQuestion's result.
fn question_detail(result: &Value) -> Option<Detail> {
    let questions = result.get("questions")?.as_array()?;
    let answers = result.get("answers")?.as_object()?;
    let mut parsed_questions = vec![];
    for q in questions {
        let question = q.get("question")?.as_str().filter(|s| !s.is_empty())?;
        parsed_questions.push(question.to_string());
    }
    for value in answers.values() {
        value.as_str()?;
    }
    let mut answered: Vec<(String, String)> = vec![];
    for question in parsed_questions {
        if let Some(answer) = answers.get(&question).and_then(Value::as_str)
            && !js_trim(answer).is_empty()
        {
            answered.push((question, answer.to_string()));
        }
    }
    let (label, _) = answered.first()?.clone();
    let text = answered
        .iter()
        .map(|(q, a)| format!("{q}\n{a}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(Detail::PlainText {
        label,
        icon: None,
        text: Some(text),
    })
}
