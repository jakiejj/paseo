//! Codex's background tasks, over the adapter's Paseo task extension.
//!
//! The native Codex adapter answers [`TASKS_METHOD`] and [`TASK_STOP_METHOD`] and sends
//! [`TASKS_CHANGED_METHOD`] when a command starts or ends or a turn finishes. Codex has no
//! notification for a background terminal exiting on its own, so a non-empty set is also
//! re-listed on a timer.

use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::{
    AdapterLink, BackgroundTasks, Task, TaskSession, TaskSink, TaskWatch, async_trait,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use paseo_provider::acp::{
    RpcError, TASK_NOT_FOUND, TASK_STOP_METHOD, TASKS_CHANGED_METHOD, TASKS_METHOD,
};

/// Change events within this window make one re-list.
const DEBOUNCE: Duration = Duration::from_millis(100);
/// How often a non-empty set is re-listed without an event.
const POLL: Duration = Duration::from_secs(2);

pub struct Codex;

#[async_trait]
impl BackgroundTasks for Codex {
    async fn watch(
        &self,
        session: TaskSession,
        sink: TaskSink,
    ) -> anyhow::Result<Option<Box<dyn TaskWatch>>> {
        if session.init["_meta"]["paseo"]["backgroundTasks"] != true {
            return Ok(None);
        }
        // Subscribe before the first list: a change between the two is then re-listed, not lost.
        let changes = session.adapter.notifications();
        let shared = Arc::new(Shared {
            adapter: session.adapter.clone(),
            session_id: session.session_id.clone(),
            sink,
            last: tokio::sync::Mutex::new(vec![]),
        });
        let first = shared.list().await?;
        *shared.last.lock().await = first.clone();
        (shared.sink)(first);
        let task = tokio::spawn(run(shared.clone(), changes));
        Ok(Some(Box::new(Watch { shared, task })))
    }
}

/// What the watch and its stop share.
struct Shared {
    adapter: Arc<dyn AdapterLink>,
    session_id: String,
    sink: TaskSink,
    /// The last set sent; held across a re-list so two refreshes reach the sink in order.
    last: tokio::sync::Mutex<Vec<Task>>,
}

impl Shared {
    async fn list(&self) -> anyhow::Result<Vec<Task>> {
        let r = self
            .adapter
            .request(TASKS_METHOD, json!({"sessionId": self.session_id}))
            .await?;
        r["tasks"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("invalid Codex task inventory"))?
            .iter()
            .map(|row| parse_task(row).ok_or_else(|| anyhow::anyhow!("invalid Codex task")))
            .collect()
    }

    /// Re-list and send the set when it changed. A failed list keeps the last set.
    async fn refresh(&self) {
        let mut last = self.last.lock().await;
        match self.list().await {
            Ok(list) if list != *last => {
                *last = list.clone();
                (self.sink)(list);
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("codex background tasks: {e:#}"),
        }
    }
}

fn parse_task(v: &Value) -> Option<Task> {
    Some(Task {
        id: v["id"].as_str()?.to_string(),
        kind: v["kind"].as_str().unwrap_or("other").to_string(),
        can_stop: Some(v["kind"] == "shell" && v["canStop"] != false),
        command: v["command"].as_str().map(String::from),
        cwd: v["cwd"].as_str().map(String::from),
        pid: v["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
        ..Default::default()
    })
}

/// Keeps the follow loop running until dropped.
struct Watch {
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait]
impl TaskWatch for Watch {
    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        let params = json!({"sessionId": self.shared.session_id, "taskId": id});
        match self.shared.adapter.request(TASK_STOP_METHOD, params).await {
            Ok(_) => {
                self.shared.refresh().await;
                Ok(true)
            }
            Err(e) if is_not_found(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<RpcError>()
        .is_some_and(|r| r.code == TASK_NOT_FOUND)
}

async fn run(shared: Arc<Shared>, mut changes: broadcast::Receiver<(String, Value)>) {
    loop {
        let polling = !shared.last.lock().await.is_empty();
        tokio::select! {
            event = changes.recv() => match event {
                Ok((method, params)) => {
                    let ours = params["sessionId"].as_str() == Some(shared.session_id.as_str());
                    if method == TASKS_CHANGED_METHOD && ours {
                        if !settle(&mut changes).await {
                            return;
                        }
                        shared.refresh().await;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => shared.refresh().await,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = tokio::time::sleep(POLL), if polling => shared.refresh().await,
        }
    }
}

/// Wait out a burst of events. `false` when the adapter closed meanwhile.
async fn settle(changes: &mut broadcast::Receiver<(String, Value)>) -> bool {
    let quiet = tokio::time::sleep(DEBOUNCE);
    tokio::pin!(quiet);
    loop {
        tokio::select! {
            _ = &mut quiet => return true,
            event = changes.recv() => {
                if let Err(broadcast::error::RecvError::Closed) = event {
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    use super::*;
    use paseo_plugin::ProviderLaunch;

    /// Lists come back in order (the last one repeats); requests are recorded.
    struct FakeAdapter {
        events: broadcast::Sender<(String, Value)>,
        lists: Mutex<Vec<Value>>,
        stop_reply: Mutex<Result<Value, RpcError>>,
        requests: Mutex<Vec<(String, Value)>>,
    }

    impl FakeAdapter {
        fn new(lists: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(16).0,
                lists: Mutex::new(lists),
                stop_reply: Mutex::new(Ok(json!({}))),
                requests: Mutex::new(vec![]),
            })
        }

        fn requests_of(&self, method: &str) -> usize {
            self.requests
                .lock()
                .expect("codex test")
                .iter()
                .filter(|(m, _)| m == method)
                .count()
        }
    }

    #[async_trait]
    impl AdapterLink for FakeAdapter {
        async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
            self.requests
                .lock()
                .expect("codex test")
                .push((method.to_string(), params));
            if method == TASK_STOP_METHOD {
                let reply = paseo_core::lock(&self.stop_reply).clone();
                return reply.map_err(anyhow::Error::new);
            }
            let mut lists = paseo_core::lock(&self.lists);
            let next = if lists.len() > 1 {
                lists.remove(0)
            } else {
                lists[0].clone()
            };
            Ok(next)
        }

        fn notifications(&self) -> broadcast::Receiver<(String, Value)> {
            self.events.subscribe()
        }
    }

    type Sunk = Arc<Mutex<Vec<Vec<Task>>>>;

    fn session(adapter: Arc<FakeAdapter>, flagged: bool) -> TaskSession {
        let init = if flagged {
            json!({"_meta": {"paseo": {"backgroundTasks": true}}})
        } else {
            json!({})
        };
        TaskSession {
            session_id: "thread-1".into(),
            cwd: PathBuf::from("/work"),
            launch: ProviderLaunch {
                command: "codex".into(),
                args: vec![],
                env: BTreeMap::new(),
            },
            init,
            adapter,
        }
    }

    fn sink() -> (Sunk, TaskSink) {
        let sunk: Sunk = Arc::new(Mutex::new(vec![]));
        let s = sunk.clone();
        let sink: TaskSink = Arc::new(move |list| paseo_core::lock(&s).push(list));
        (sunk, sink)
    }

    fn task_json(id: &str) -> Value {
        json!({"id": id, "kind": "shell", "command": "sleep 9", "cwd": "/work", "pid": 42})
    }

    fn task(id: &str) -> Task {
        Task {
            id: id.into(),
            kind: "shell".into(),
            can_stop: Some(true),
            command: Some("sleep 9".into()),
            cwd: Some("/work".into()),
            pid: Some(42),
            ..Default::default()
        }
    }

    async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ok() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn no_watch_without_the_extension_flag() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": [task_json("a")]})]);
        let (sunk, sink) = sink();
        let watch = Codex
            .watch(session(adapter.clone(), false), sink)
            .await
            .expect("codex test");
        assert!(watch.is_none());
        assert!(paseo_core::lock(&adapter.requests).is_empty());
        assert!(paseo_core::lock(&sunk).is_empty());
    }

    #[tokio::test]
    async fn initial_list_reaches_the_sink() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": [task_json("a")]})]);
        let (sunk, sink) = sink();
        let _watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        assert_eq!(*paseo_core::lock(&sunk), vec![vec![task("a")]]);
        let requests = paseo_core::lock(&adapter.requests).clone();
        assert_eq!(
            requests[0],
            (TASKS_METHOD.to_string(), json!({"sessionId": "thread-1"}))
        );
    }

    #[tokio::test]
    async fn task_veto_survives_malformed_inventory() {
        let mut locked = task_json("locked");
        locked["canStop"] = json!(false);
        let adapter = FakeAdapter::new(vec![
            json!({"tasks": [locked]}),
            json!({"tasks": [{}]}),
            json!({}),
        ]);
        let (sunk, sink) = sink();
        let shared = Shared {
            adapter,
            session_id: "thread-1".into(),
            sink,
            last: tokio::sync::Mutex::new(vec![]),
        };
        for _ in 0..3 {
            shared.refresh().await;
        }
        let rows = paseo_core::lock(&sunk);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].can_stop, Some(false));
    }

    #[tokio::test]
    async fn changed_event_relists_and_sinks_only_real_changes() {
        let adapter = FakeAdapter::new(vec![
            json!({"tasks": [task_json("a")]}),
            json!({"tasks": [task_json("a")]}),
            json!({"tasks": [task_json("a"), task_json("b")]}),
        ]);
        let (sunk, sink) = sink();
        let _watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");

        // Same set again: re-listed, not sent.
        adapter
            .events
            .send((
                TASKS_CHANGED_METHOD.into(),
                json!({"sessionId": "thread-1"}),
            ))
            .expect("codex test");
        wait_for("the first re-list", || {
            adapter.requests_of(TASKS_METHOD) >= 2
        })
        .await;
        tokio::time::sleep(DEBOUNCE + Duration::from_millis(50)).await;
        assert_eq!(paseo_core::lock(&sunk).len(), 1);

        // A new task: sent.
        adapter
            .events
            .send((
                TASKS_CHANGED_METHOD.into(),
                json!({"sessionId": "thread-1"}),
            ))
            .expect("codex test");
        wait_for("the new task", || paseo_core::lock(&sunk).len() == 2).await;
        assert_eq!(paseo_core::lock(&sunk)[1], vec![task("a"), task("b")]);
    }

    #[tokio::test]
    async fn other_sessions_and_methods_do_not_relist() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": [task_json("a")]})]);
        let (_sunk, sink) = sink();
        let _watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        adapter
            .events
            .send((
                TASKS_CHANGED_METHOD.into(),
                json!({"sessionId": "thread-2"}),
            ))
            .expect("codex test");
        adapter
            .events
            .send(("_paseo/other".into(), json!({"sessionId": "thread-1"})))
            .expect("codex test");
        tokio::time::sleep(DEBOUNCE + Duration::from_millis(50)).await;
        assert_eq!(adapter.requests_of(TASKS_METHOD), 1);
    }

    #[tokio::test]
    async fn non_empty_set_is_polled_without_events() {
        let adapter = FakeAdapter::new(vec![
            json!({"tasks": [task_json("a")]}),
            json!({"tasks": []}),
        ]);
        let (sunk, sink) = sink();
        let _watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        wait_for("the poll to see the exit", || {
            paseo_core::lock(&sunk).len() == 2
        })
        .await;
        assert_eq!(paseo_core::lock(&sunk)[1], Vec::<Task>::new());
    }

    #[tokio::test]
    async fn dropping_the_watch_stops_following() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": [task_json("a")]})]);
        let (_sunk, sink) = sink();
        let watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        drop(watch);
        tokio::time::sleep(POLL + Duration::from_millis(100)).await;
        assert_eq!(adapter.requests_of(TASKS_METHOD), 1);
    }

    #[tokio::test]
    async fn stop_maps_not_found_to_false() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": [task_json("a")]})]);
        *paseo_core::lock(&adapter.stop_reply) = Err(RpcError {
            code: TASK_NOT_FOUND,
            message: "no background task a".into(),
            data: None,
        });
        let (sunk, sink) = sink();
        let watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        assert!(!watch.stop("a").await.expect("codex test"));
        assert_eq!(paseo_core::lock(&sunk).len(), 1);
    }

    #[tokio::test]
    async fn stop_success_relists_and_sinks() {
        let adapter = FakeAdapter::new(vec![
            json!({"tasks": [task_json("a")]}),
            json!({"tasks": []}),
        ]);
        let (sunk, sink) = sink();
        let watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        assert!(watch.stop("a").await.expect("codex test"));
        assert_eq!(paseo_core::lock(&sunk)[1], Vec::<Task>::new());
        let stops: Vec<Value> = adapter
            .requests
            .lock()
            .expect("codex test")
            .iter()
            .filter(|(m, _)| m == TASK_STOP_METHOD)
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(stops, vec![json!({"sessionId": "thread-1", "taskId": "a"})]);
    }

    #[tokio::test]
    async fn stop_other_errors_propagate() {
        let adapter = FakeAdapter::new(vec![json!({"tasks": []})]);
        *paseo_core::lock(&adapter.stop_reply) = Err(RpcError::internal("boom"));
        let (_sunk, sink) = sink();
        let watch = Codex
            .watch(session(adapter.clone(), true), sink)
            .await
            .expect("codex test")
            .expect("watch");
        assert!(watch.stop("a").await.is_err());
    }
}
