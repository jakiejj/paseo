#![allow(dead_code)] // The live timeline and the history replay call it as their turns land.

//! Port of `task-state.ts`: Claude's todo list, kept from its `TodoWrite` snapshots and its
//! `TaskCreate`, `TaskUpdate` and `TaskList` results, as the `plan` the timeline shows.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::super::js::{trim, trimmed};

/// A task's status: what `taskStatus` keeps (`deleted` is never stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    InProgress,
    Completed,
    Deleted,
}

impl Status {
    /// `taskStatus`: the three names Claude uses, `deleted` included; anything else is pending.
    fn of(value: Option<&Value>) -> Status {
        match value.and_then(Value::as_str) {
            Some("completed") => Status::Completed,
            Some("deleted") => Status::Deleted,
            Some("in_progress") => Status::InProgress,
            _ => Status::Pending,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Status::Pending | Status::Deleted => "pending",
            Status::InProgress => "in_progress",
            Status::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone)]
struct Task {
    id: String,
    text: String,
    status: Status,
    active_form: Option<String>,
    /// A legacy task without an id takes one after its other fields (`{...item, id}`), which
    /// shows in the order the task's fields are written.
    id_last: bool,
}

impl Task {
    fn completed(&self) -> bool {
        self.status == Status::Completed
    }
}

/// A task call the state is waiting for the result of (`PendingTaskTool`).
#[derive(Debug, Clone)]
struct PendingCall {
    name: &'static str,
    input: Map<String, Value>,
}

/// The tasks by id, in the order they were first set.
#[derive(Debug, Default)]
pub struct TaskState {
    tasks: Vec<Task>,
    calls: HashMap<String, PendingCall>,
    applied: HashSet<String>,
}

fn record(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// `toolUses`: the message's `tool_use` blocks.
fn tool_uses(message: &Value) -> Vec<&Value> {
    message["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .collect()
}

/// `toolResultId`: the id of the message's first `tool_result` block.
fn tool_result_id(message: &Value) -> Option<String> {
    let blocks = message["message"]["content"].as_array()?;
    let first = blocks.iter().find(|b| b["type"] == "tool_result")?;
    trimmed(&first["tool_use_id"])
}

/// `structuredResult`: the message's structured tool result.
fn structured_result(message: &Value) -> Option<&Map<String, Value>> {
    record(&message["toolUseResult"]).or_else(|| record(&message["tool_use_result"]))
}

fn task_tool_name(name: &str) -> Option<&'static str> {
    match name {
        "TodoWrite" => Some("TodoWrite"),
        "TaskCreate" => Some("TaskCreate"),
        "TaskUpdate" => Some("TaskUpdate"),
        "TaskList" => Some("TaskList"),
        _ => None,
    }
}

impl TaskState {
    /// Port of `observe`: the todo snapshot this message changes, if any.
    pub fn observe(&mut self, message: &Value) -> Option<Value> {
        record(message)?;
        let mut snapshot = None;
        for block in tool_uses(message) {
            let (Some(id), Some(name)) = (trimmed(&block["id"]), block["name"].as_str().map(trim))
            else {
                continue;
            };
            let Some(name) = task_tool_name(name) else {
                continue;
            };
            let input = record(&block["input"]).cloned().unwrap_or_default();
            if name == "TodoWrite" {
                snapshot = Some(self.replace_legacy_todos(field(&input, "todos")));
            }
            self.calls.insert(id, PendingCall { name, input });
        }
        let Some(result_id) = tool_result_id(message) else {
            return snapshot;
        };
        if self.applied.contains(&result_id) {
            return snapshot;
        }
        let Some(call) = self.calls.remove(&result_id) else {
            return snapshot;
        };
        self.applied.insert(result_id);
        self.apply_result(&call, structured_result(message))
            .or(snapshot)
    }

    /// Port of `reset`.
    /// The state a new session or a replayed transcript starts from.
    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.tasks.clear();
        self.calls.clear();
        self.applied.clear();
    }

    /// Port of `replaceLegacyTodos`: a `TodoWrite` snapshot replaces the list.
    fn replace_legacy_todos(&mut self, value: &Value) -> Value {
        self.tasks.clear();
        if let Some(items) = value.as_array() {
            for (index, task_value) in items.iter().enumerate() {
                let Some(item) = to_task(task_value) else {
                    continue;
                };
                // A task without an id takes its position in the list (`legacy:<index>`).
                let id_last = item.id.is_empty();
                let id = if id_last {
                    format!("legacy:{index}")
                } else {
                    item.id.clone()
                };
                set_task(
                    &mut self.tasks,
                    Task {
                        id,
                        id_last,
                        ..item
                    },
                );
            }
        }
        self.snapshot()
    }

    /// Port of `applyResult`.
    fn apply_result(
        &mut self,
        call: &PendingCall,
        result: Option<&Map<String, Value>>,
    ) -> Option<Value> {
        if result.and_then(|r| r.get("success")) == Some(&Value::Bool(false)) {
            return None;
        }
        match call.name {
            "TaskCreate" => self.apply_create(&call.input, result),
            "TaskUpdate" => self.apply_update(&call.input, result),
            "TaskList" => self.apply_list(result),
            _ => None,
        }
    }

    /// Port of `applyCreate`.
    fn apply_create(
        &mut self,
        input: &Map<String, Value>,
        result: Option<&Map<String, Value>>,
    ) -> Option<Value> {
        let result_task = result.and_then(|r| r.get("task")).and_then(record);
        let id = result_task
            .and_then(|t| trimmed(field(t, "id")))
            .or_else(|| result.and_then(|r| trimmed(field(r, "taskId"))))?;
        let text = result_task
            .and_then(|t| trimmed(field(t, "subject")))
            .or_else(|| trimmed(field(input, "subject")))?;
        let active_form = trimmed(field(input, "activeForm"));
        set_task(
            &mut self.tasks,
            Task {
                id,
                text,
                status: Status::Pending,
                active_form,
                id_last: false,
            },
        );
        Some(self.snapshot())
    }

    /// Port of `applyUpdate`.
    fn apply_update(
        &mut self,
        input: &Map<String, Value>,
        result: Option<&Map<String, Value>>,
    ) -> Option<Value> {
        let id = trimmed(field(input, "taskId"))
            .or_else(|| result.and_then(|r| trimmed(field(r, "taskId"))))?;
        let index = self.tasks.iter().position(|t| t.id == id)?;
        // `input.status ?? result.statusChange.to`, and retained when both are absent.
        let status_value = non_null(input.get("status")).or_else(|| {
            result
                .and_then(|r| r.get("statusChange"))
                .and_then(record)
                .and_then(|c| c.get("to"))
        });
        let status = match status_value {
            None => self.tasks[index].status,
            Some(value) => Status::of(Some(value)),
        };
        if status == Status::Deleted {
            self.tasks.remove(index);
            return Some(self.snapshot());
        }
        let current = &mut self.tasks[index];
        if let Some(text) = trimmed(field(input, "subject")) {
            current.text = text;
        }
        if let Some(active_form) = trimmed(field(input, "activeForm")) {
            current.active_form = Some(active_form);
        }
        current.status = status;
        Some(self.snapshot())
    }

    /// Port of `applyList`.
    fn apply_list(&mut self, result: Option<&Map<String, Value>>) -> Option<Value> {
        let tasks = result?.get("tasks")?.as_array()?;
        self.tasks.clear();
        for task_value in tasks {
            if let Some(item) = to_task(task_value)
                && !item.id.is_empty()
            {
                let id = item.id.clone();
                set_task(
                    &mut self.tasks,
                    Task {
                        id,
                        id_last: false,
                        ..item
                    },
                );
            }
        }
        Some(self.snapshot())
    }

    /// Port of `snapshot`: the `todo` timeline item.
    fn snapshot(&self) -> Value {
        let items: Vec<Value> = self.tasks.iter().map(task_json).collect();
        json!({"type": "todo", "items": items})
    }
}

/// A field of an object read as JS does: a missing key is `undefined`, read here as null.
fn field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&Value::Null)
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

/// Port of `toTaskItem`. Tasks without an id keep an empty one here; the caller decides.
fn to_task(value: &Value) -> Option<Task> {
    let task = record(value)?;
    let text = trimmed(&task.get("subject").cloned().unwrap_or(Value::Null))
        .or_else(|| trimmed(&task.get("content").cloned().unwrap_or(Value::Null)))
        .or_else(|| trimmed(&task.get("text").cloned().unwrap_or(Value::Null)))?;
    let status = Status::of(task.get("status"));
    if status == Status::Deleted {
        return None;
    }
    let id = trimmed(&task.get("id").cloned().unwrap_or(Value::Null))
        .or_else(|| trimmed(&task.get("taskId").cloned().unwrap_or(Value::Null)))
        .unwrap_or_default();
    let active_form = trimmed(&task.get("activeForm").cloned().unwrap_or(Value::Null))
        .or_else(|| trimmed(&task.get("active_form").cloned().unwrap_or(Value::Null)));
    Some(Task {
        id,
        text,
        status,
        active_form,
        id_last: false,
    })
}

/// `tasks.set(id, item)`: a task keeps its place when its id is set again.
fn set_task(tasks: &mut Vec<Task>, task: Task) {
    match tasks.iter_mut().find(|t| t.id == task.id) {
        Some(existing) => *existing = task,
        None => tasks.push(task),
    }
}

fn task_json(task: &Task) -> Value {
    let mut o = Map::new();
    if !task.id_last && !task.id.is_empty() {
        o.insert("id".into(), json!(task.id));
    }
    o.insert("text".into(), json!(task.text));
    o.insert("status".into(), json!(task.status.name()));
    o.insert("completed".into(), json!(task.completed()));
    if let Some(active_form) = &task.active_form {
        o.insert("activeForm".into(), json!(active_form));
    }
    if task.id_last && !task.id.is_empty() {
        o.insert("id".into(), json!(task.id));
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::TaskState;

    fn use_block(id: &str, name: &str, input: Value) -> Value {
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}})
    }

    fn result(id: &str, structured: Value) -> Value {
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": structured})
    }

    #[test]
    fn accumulates_task_create_and_update_by_id() {
        let mut state = TaskState::default();
        state.observe(&use_block(
            "c",
            "TaskCreate",
            json!({"subject": "Alpha", "activeForm": "Doing alpha"}),
        ));
        assert_eq!(
            state.observe(&result(
                "c",
                json!({"task": {"id": "1", "subject": "Alpha"}})
            )),
            Some(
                json!({"type": "todo", "items": [{"id": "1", "text": "Alpha", "status": "pending", "completed": false, "activeForm": "Doing alpha"}]})
            )
        );
        state.observe(&use_block(
            "u",
            "TaskUpdate",
            json!({"taskId": "1", "status": "in_progress"}),
        ));
        assert_eq!(
            state.observe(&result("u", json!({"success": true, "taskId": "1"}))),
            Some(
                json!({"type": "todo", "items": [{"id": "1", "text": "Alpha", "status": "in_progress", "completed": false, "activeForm": "Doing alpha"}]})
            )
        );
    }

    #[test]
    fn removes_deleted_tasks_and_ignores_replayed_results() {
        let mut state = TaskState::default();
        state.observe(&use_block(
            "create",
            "TaskCreate",
            json!({"subject": "Disposable"}),
        ));
        state.observe(&result(
            "create",
            json!({"task": {"id": "1", "subject": "Disposable"}}),
        ));
        state.observe(&use_block(
            "delete",
            "TaskUpdate",
            json!({"taskId": "1", "status": "deleted"}),
        ));
        let replay = result("delete", json!({"success": true, "taskId": "1"}));
        assert_eq!(
            state.observe(&replay),
            Some(json!({"type": "todo", "items": []}))
        );
        assert_eq!(state.observe(&replay), None);
    }

    #[test]
    fn preserves_status_when_update_changes_only_descriptive_fields() {
        let mut state = TaskState::default();
        state.observe(&use_block(
            "create",
            "TaskCreate",
            json!({"subject": "Original"}),
        ));
        state.observe(&result(
            "create",
            json!({"task": {"id": "1", "subject": "Original"}}),
        ));
        state.observe(&use_block(
            "complete",
            "TaskUpdate",
            json!({"taskId": "1", "status": "completed"}),
        ));
        state.observe(&result("complete", json!({"success": true, "taskId": "1"})));
        state.observe(&use_block(
            "rename",
            "TaskUpdate",
            json!({"taskId": "1", "subject": "Renamed"}),
        ));
        assert_eq!(
            state.observe(&result("rename", json!({"success": true, "taskId": "1"}))),
            Some(
                json!({"type": "todo", "items": [{"id": "1", "text": "Renamed", "status": "completed", "completed": true}]})
            )
        );
    }

    #[test]
    fn replaces_state_from_todo_write_snapshots_with_legacy_ids() {
        let mut state = TaskState::default();
        let snapshot = state.observe(&use_block(
            "todo",
            "TodoWrite",
            json!({"todos": [{"content": "One", "status": "in_progress"}, {"content": "", "status": "pending"}, {"content": "Done", "status": "completed"}, {"subject": "Gone", "status": "deleted"}]}),
        ));
        assert_eq!(
            snapshot,
            Some(json!({"type": "todo", "items": [
                {"id": "legacy:0", "text": "One", "status": "in_progress", "completed": false},
                {"id": "legacy:2", "text": "Done", "status": "completed", "completed": true}
            ]}))
        );
    }

    #[test]
    fn does_not_confuse_the_subagent_task_tool_with_task_tracking() {
        let mut state = TaskState::default();
        assert_eq!(
            state.observe(&use_block("x", "Task", json!({"subject": "Nope"}))),
            None
        );
        assert_eq!(
            state.observe(&result(
                "x",
                json!({"task": {"id": "9", "subject": "Nope"}})
            )),
            None
        );
    }
}
