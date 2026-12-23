//! What a connection does with a process that has a grace period: the native Claude CLI.
use super::*;
use std::time::{Duration, Instant};

/// Hands the process's lines to the test, and answers each `ask` as the reader sees it.
struct Lines(mpsc::UnboundedSender<Value>);

#[async_trait::async_trait]
impl Handler for Lines {
    async fn notification(&self, _: &Arc<Conn>, _: &str, _: Value) {}
    async fn request(&self, _: &Arc<Conn>, method: &str, _: Value) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }
    async fn closed(&self, _: &Arc<Conn>) {}
    async fn message(&self, conn: &Arc<Conn>, msg: Value) {
        if msg.get("ask").is_some() {
            let _ = conn.send_raw(&json!({"answer": msg["ask"]})).await;
        }
        let _ = self.0.send(msg);
    }
}

fn shell(script: &str) -> (Arc<Conn>, mpsc::UnboundedReceiver<Value>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let launch = Launch {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        env: std::env::vars().collect(),
        adapter: Adapter::Acp,
    };
    let conn = Conn::spawn_exact(
        &launch,
        &std::env::temp_dir(),
        Arc::new(Lines(tx)),
        Duration::from_millis(500),
    )
    .unwrap();
    (conn, rx)
}

async fn next(lines: &mut mpsc::UnboundedReceiver<Value>, key: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = lines.recv().await.expect("the process ended");
            if let Some(value) = line.get(key) {
                return value.clone();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {key} line"))
}

fn alive(pid: i64) -> bool {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

async fn gone(pid: i64, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// The SDK's `ProcessTransport.write` queues. Waiting for the pipe here would stop the reader,
/// and a process that writes before it reads would then never read.
#[tokio::test]
async fn a_full_stdin_does_not_stop_the_reader() {
    let big = json!({"prompt": "x".repeat(2 << 20)});
    let answers: usize = (0..4000)
        .map(|i| json!({"answer": i}).to_string().len() + 1)
        .sum();
    let bytes = big.to_string().len() + 1 + answers;
    let (conn, mut lines) = shell(&format!(
        r#"echo '{{"ready":1}}'; sleep 0.3; i=0
        while [ $i -lt 4000 ]; do echo "{{\"ask\":$i,\"pad\":\"0123456789012345678901234567890123456789\"}}"; i=$((i+1)); done
        echo "{{\"read\":$(head -c {bytes} | wc -c)}}"; exec sleep 30"#
    ));
    next(&mut lines, "ready").await;
    let writer = conn.clone();
    tokio::spawn(async move { writer.send_raw(&big).await });
    assert_eq!(next(&mut lines, "read").await, json!(bytes));
    conn.kill().await;
}

/// `terminateWithTreeKill`: Claude Code starts its shells in process groups of their own.
#[tokio::test]
async fn a_kill_reaches_children_in_other_process_groups() {
    for ignore_term in ["", "trap '' TERM;"] {
        let (conn, mut lines) = shell(&format!(
            r#"{ignore_term} set -m; sleep 300 & echo "{{\"child\":$!}}"; while :; do sleep 0.1; done"#
        ));
        let child = next(&mut lines, "child").await.as_i64().unwrap();
        let leader = i64::from(conn.pid().unwrap());
        assert!(alive(child));
        conn.kill().await;
        let ended = gone(child, Duration::from_secs(3)).await;
        if !ended {
            let pid = rustix::process::Pid::from_raw(child as i32).unwrap();
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        assert!(ended, "the child outlived a kill ({ignore_term:?})");
        assert!(gone(leader, Duration::from_secs(3)).await);
    }
}

/// The process is linked after the runtime has its end of the pair.
#[tokio::test]
async fn an_in_process_end_waits_for_the_process_linked_to_it() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let handler = Arc::new(Lines(tx));
    let (ours, _agent) = Conn::in_process_as(handler.clone(), handler, None, true);
    let (process, mut lines) = shell(r#"echo '{"ready":1}'; exec sleep 300"#);
    next(&mut lines, "ready").await;
    ours.link(Some(process.clone()));
    let wait = Duration::from_millis(300);
    assert!(
        tokio::time::timeout(wait, ours.wait_for_process_exit())
            .await
            .is_err(),
        "reported an exit while the process runs"
    );
    ours.kill().await;
    tokio::time::timeout(Duration::from_secs(5), ours.wait_for_process_exit())
        .await
        .expect("the exit");
    assert!(!alive(i64::from(process.pid().unwrap())));
}

/// Node's `exit` event, which does not wait for stdout to close.
#[tokio::test]
async fn an_exit_shows_while_a_child_holds_stdout_open() {
    let (conn, _lines) = shell("sleep 6 & exit 3");
    tokio::time::timeout(Duration::from_secs(2), conn.wait_for_process_exit())
        .await
        .expect("the exit");
}

/// `terminateWithTreeKill` returns "already-exited": the group's number may be a stranger's by
/// now. What the process left in its group stands for that stranger.
#[tokio::test]
async fn a_kill_after_the_exit_signals_nothing() {
    let (conn, mut lines) = shell(r#"sleep 30 >&2 & echo "{\"child\":$!}"; exit 0"#);
    let child = next(&mut lines, "child").await.as_i64().unwrap();
    tokio::time::timeout(Duration::from_secs(5), conn.wait_for_process_exit())
        .await
        .expect("the exit");
    conn.kill().await;
    // Past the grace period, when a kill would send SIGKILL.
    let ended = gone(child, Duration::from_millis(900)).await;
    let pid = rustix::process::Pid::from_raw(child as i32).unwrap();
    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    assert!(!ended, "a group that is no longer ours was signalled");
}
