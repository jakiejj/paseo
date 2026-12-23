//! Codex item projections through the agent timeline.
mod items {
    mod tests {
        use paseo_codex::codex::items::{history, replay, tool_call};
        use serde_json::{Value, json};

        /// Feeds ACP updates through the daemon's timeline and returns each tool call's
        /// `(tool_call_id, name, status, detail, error)` as the app reads them.
        fn tool_rows(updates: &[Value]) -> Vec<(String, String, String, Value, Option<String>)> {
            let mut tl = crate::timeline::Timeline::new("agt", 0);
            let now = std::time::Instant::now();
            let mut rows: Vec<paseo_protocol::types::TimelineItem> = vec![];
            for e in updates.iter().flat_map(|u| tl.apply(u, now)) {
                match rows.iter_mut().find(|i| i.id == e.item.id) {
                    Some(i) => *i = e.item,
                    None => rows.push(e.item),
                }
            }
            rows.iter()
                .filter(|i| i.kind == paseo_protocol::types::TimelineKind::ToolCall)
                .map(|i| {
                    let d = &i.data;
                    let name = d["tool_name"]
                        .as_str()
                        .or(d["title"].as_str())
                        .unwrap_or_default();
                    (
                        d["tool_call_id"].as_str().unwrap_or_default().to_string(),
                        name.to_string(),
                        d["status"].as_str().unwrap_or_default().to_string(),
                        d["detail"].clone(),
                        d["error"].as_str().map(String::from),
                    )
                })
                .collect()
        }

        fn sleep_detail(label: &str, text: &str) -> Value {
            json!({"type": "plain_text", "label": label, "icon": "wrench", "text": text})
        }

        /// TS: "emits a Codex sleep item as a running tool call and settles it on completion".
        #[test]
        fn a_sleep_item_runs_then_settles() {
            let item = json!({"type": "sleep", "id": "sleep-live", "durationMs": 300_000});
            let started = tool_call(&item, true).expect("sleep is a tool call");
            assert_eq!(started["status"], "in_progress");
            let rows = tool_rows(std::slice::from_ref(&started));
            assert_eq!(
                rows,
                vec![(
                    "sleep-live".into(),
                    "sleep".into(),
                    "in_progress".into(),
                    sleep_detail("5m", "Sleeping for 5m"),
                    None
                )]
            );
            let done = tool_call(&item, false).expect("sleep is a tool call");
            assert_eq!(done["sessionUpdate"], "tool_call_update");
            assert_eq!(
                tool_rows(&[started, done]),
                vec![(
                    "sleep-live".into(),
                    "sleep".into(),
                    "completed".into(),
                    sleep_detail("5m", "Slept for 5m"),
                    None
                )]
            );
        }

        /// TS: "replays Codex sleep items from history, leaving an unfinished sleep running".
        #[test]
        fn replayed_sleeps_stay_running_only_while_their_turn_is_on_them() {
            let thread = json!({"turns": [
                {"id": "turn-done", "completedAt": 1_780_000_000,
                 "items": [{"type": "sleep", "id": "sleep-done", "durationMs": 90_000}]},
                {"id": "turn-active", "completedAt": null, "items": [
                    {"type": "sleep", "id": "sleep-woke", "durationMs": 60_000},
                    {"type": "agentMessage", "id": "after-sleep", "text": "Back."},
                    {"type": "sleep", "id": "sleep-active", "durationMs": 3_600_000},
                ]},
            ]});
            let updates: Vec<Value> = history(&thread)
                .flat_map(|(item, in_flight)| replay(item, in_flight))
                .collect();
            let rows: Vec<_> = tool_rows(&updates)
                .into_iter()
                .map(|(id, _, status, detail, _)| (id, status, detail))
                .collect();
            assert_eq!(
                rows,
                vec![
                    (
                        "sleep-done".into(),
                        "completed".into(),
                        sleep_detail("1m 30s", "Slept for 1m 30s")
                    ),
                    (
                        "sleep-woke".into(),
                        "completed".into(),
                        sleep_detail("1m", "Slept for 1m")
                    ),
                    (
                        "sleep-active".into(),
                        "in_progress".into(),
                        sleep_detail("1h", "Sleeping for 1h")
                    ),
                ]
            );
        }

        /// TS: "describes a Codex sleep item %j as %j".
        #[test]
        fn sleep_durations_read_as_ts_formats_them() {
            for (fields, label, text) in [
                (json!({"durationMs": 30_000}), "30s", "Slept for 30s"),
                (json!({"durationMs": 900}), "<1s", "Slept for <1s"),
                (
                    json!({"durationMs": 3_599_000}),
                    "59m 59s",
                    "Slept for 59m 59s",
                ),
                (
                    json!({"durationMs": 9_000_000}),
                    "2h 30m",
                    "Slept for 2h 30m",
                ),
                (json!({"durationMs": 7_200_000}), "2h", "Slept for 2h"),
                (json!({"durationMs": 0}), "Sleep", "Slept"),
                (json!({}), "Sleep", "Slept"),
            ] {
                let mut item = json!({"type": "sleep", "id": "sleep-1"});
                item.as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
                let rows = tool_rows(&replay(&item, false));
                assert_eq!(
                    rows,
                    vec![(
                        "sleep-1".into(),
                        "sleep".into(),
                        "completed".into(),
                        sleep_detail(label, text),
                        None
                    )],
                    "{item}"
                );
            }
        }

        /// TS tool-call-mapper: "reports command exit code %i without changing failed status".
        #[test]
        fn a_failed_command_reports_its_exit_code() {
            for code in [1, 127] {
                let item = json!({"type": "commandExecution", "id": "failed-search", "status": "failed",
                "command": "rg missing existing.txt", "aggregatedOutput": "diagnostic output",
                "exitCode": code});
                let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
                let (id, _, status, detail, error) = &rows[0];
                assert_eq!((id.as_str(), status.as_str()), ("failed-search", "failed"));
                assert_eq!(
                    error.as_deref(),
                    Some(format!("Command exited with code {code}").as_str())
                );
                assert_eq!(detail["type"], "shell");
                assert_eq!(detail["command"], "rg missing existing.txt");
                assert_eq!(detail["output"], "diagnostic output");
                assert_eq!(detail["exit_code"], code);
            }
        }

        /// TS: "keeps generic failure for an invocation failure" and "preserves an explicit
        /// command error even with an exit code".
        #[test]
        fn a_command_that_could_not_start_keeps_the_generic_failure() {
            for code in [json!(-1), Value::Null] {
                let item = json!({"type": "commandExecution", "id": "invocation-failure",
                "status": "failed", "command": "pwd", "exitCode": code});
                let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
                assert_eq!(rows[0].4.as_deref(), Some("Tool call failed"), "{code}");
            }
            let item = json!({"type": "commandExecution", "id": "invocation-failure", "status": "failed",
            "command": "pwd", "exitCode": 1, "error": {"message": "Invocation denied", "code": "DENIED"}});
            let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
            assert_eq!(rows[0].4.as_deref(), Some("Invocation denied"));
            // A command that exits 0 is not failed and carries no message.
            let ok = json!({"type": "commandExecution", "id": "ok", "status": "completed",
            "command": "true", "exitCode": 0});
            assert_eq!(
                tool_call(&ok, false).unwrap()["rawOutput"],
                json!({"exitCode": 0})
            );
        }

        /// TS: "replays failed command exit codes and invocation errors from Codex history".
        #[test]
        fn replayed_failed_commands_keep_their_exit_codes() {
            let thread = json!({"turns": [{"completedAt": 1, "items": [
                {"type": "commandExecution", "id": "history-exit", "status": "failed",
                 "command": "rg missing existing.txt", "exitCode": 1},
                {"type": "commandExecution", "id": "history-invocation", "status": "failed",
                 "command": "pwd", "exitCode": -1},
            ]}]});
            let updates: Vec<Value> = history(&thread)
                .flat_map(|(item, in_flight)| replay(item, in_flight))
                .collect();
            let rows: Vec<_> = tool_rows(&updates)
                .into_iter()
                .map(|(id, _, status, detail, error)| {
                    (id, status, detail["exit_code"].clone(), error)
                })
                .collect();
            assert_eq!(
                rows,
                vec![
                    (
                        "history-exit".into(),
                        "failed".into(),
                        json!(1),
                        Some("Command exited with code 1".into())
                    ),
                    (
                        "history-invocation".into(),
                        "failed".into(),
                        json!(-1),
                        Some("Tool call failed".into())
                    ),
                ]
            );
        }

        /// The timeline's search detail of a finished Codex item.
        fn codex_detail(item: Value) -> Value {
            let mut tl = crate::timeline::Timeline::new("a", 0);
            let mut last = Value::Null;
            for started in [true, false] {
                let u = tool_call(&item, started).expect("tool call");
                if let Some(e) = tl.apply(&u, std::time::Instant::now()).pop() {
                    last = e.item.data;
                }
            }
            last["detail"].clone()
        }

        /// TS codex/tool-call-mapper.test.ts: "maps Codex web search results to webResults".
        #[test]
        fn web_search_results_are_web_results() {
            let opened = codex_detail(json!({
                "type": "webSearch", "id": "codex-open-page", "status": "completed",
                "query": "https://chatgpt.com/s/t_example",
                "action": {"type": "openPage", "url": "https://chatgpt.com/s/t_example"},
                "results": [{"type": "text_result", "domain": "chatgpt.com", "ref_id": "turn0view0",
                    "snippet": "Total lines: 40", "title": "ChatGPT - Example plan",
                    "url": "https://chatgpt.com/s/t_example"}],
            }));
            assert_eq!(
                opened,
                json!({"type": "search", "query": "https://chatgpt.com/s/t_example",
                "tool_name": "web_search", "web_results": [
                    {"title": "ChatGPT - Example plan", "url": "https://chatgpt.com/s/t_example"}]})
            );

            let searched = codex_detail(json!({
                "type": "webSearch", "id": "codex-search-results", "status": "completed",
                "query": "react native onLayout",
                "action": {"type": "search", "query": "react native onLayout", "queries": null},
                "results": [
                    {"type": "text_result", "title": "View", "url": "https://reactnative.dev/docs/view"},
                    {"type": "text_result", "title": "View (again)",
                        "url": "https://reactnative.dev/docs/view"},
                    {"type": "text_result", "title": null,
                        "url": "https://github.com/facebook/react-native"},
                    {"type": "text_result", "title": "Local", "url": "file:///etc/hosts"},
                    {"type": "image_result", "thumbnail_url": "https://example.com/a.png"},
                    "plain text summary",
                ],
            }));
            assert_eq!(
                searched,
                json!({"type": "search", "query": "react native onLayout",
                "tool_name": "web_search", "web_results": [
                    {"title": "View", "url": "https://reactnative.dev/docs/view"},
                    {"title": "https://github.com/facebook/react-native",
                     "url": "https://github.com/facebook/react-native"}]})
            );

            let no_results = codex_detail(json!({
                "type": "webSearch", "id": "codex-search-empty", "status": "completed",
                "query": "nothing here", "action": {"type": "search", "query": "nothing here"},
                "results": [],
            }));
            assert_eq!(
                no_results,
                json!({"type": "search", "query": "nothing here", "tool_name": "web_search"})
            );
        }

        /// TS: "maps results for a page opened by reference ID without a display query".
        #[test]
        fn web_search_results_without_a_display_query() {
            let d = codex_detail(json!({
                "type": "webSearch", "id": "codex-open-by-reference", "status": "completed",
                "query": "", "action": {"type": "other"},
                "results": [{"type": "text_result", "ref_id": "turn0view0",
                    "title": "Example page", "url": "https://example.com/page"}],
            }));
            assert_eq!(
                d,
                json!({"type": "search", "query": "", "tool_name": "web_search",
                "web_results": [{"title": "Example page", "url": "https://example.com/page"}]})
            );
        }
    }
}
