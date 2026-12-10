use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const SLOW_CALL_THRESHOLD: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct CallDiagnostics(Mutex<RunningCalls>);

#[derive(Default)]
struct RunningCalls {
    next_id: u64,
    active: HashMap<u64, RunningCall>,
}

struct RunningCall {
    connection: Arc<()>,
    concurrency: Concurrency,
}

struct Concurrency {
    connection_at_start: usize,
    connection_peak: usize,
    daemon_at_start: usize,
    daemon_peak: usize,
}

impl CallDiagnostics {
    pub(super) fn start(&self, connection: Arc<()>, queued_at: Instant) -> Call<'_> {
        let mut running = crate::lock(&self.0);
        let started = Instant::now();
        let daemon_count = running.active.len() + 1;
        let connection_count = running
            .active
            .values()
            .filter(|active| Arc::ptr_eq(&active.connection, &connection))
            .count()
            + 1;
        for call in running.active.values_mut() {
            if Arc::ptr_eq(&call.connection, &connection) {
                call.concurrency.connection_peak =
                    call.concurrency.connection_peak.max(connection_count);
            }
            call.concurrency.daemon_peak = call.concurrency.daemon_peak.max(daemon_count);
        }
        let id = running.next_id;
        running.next_id += 1;
        running.active.insert(
            id,
            RunningCall {
                connection,
                concurrency: Concurrency {
                    connection_at_start: connection_count,
                    connection_peak: connection_count,
                    daemon_at_start: daemon_count,
                    daemon_peak: daemon_count,
                },
            },
        );
        Call {
            diagnostics: self,
            id: Some(id),
            queued_at,
            started,
        }
    }
}

/// Held only during execution. Dropping the call future on cancellation releases its count.
pub(super) struct Call<'a> {
    diagnostics: &'a CallDiagnostics,
    id: Option<u64>,
    queued_at: Instant,
    started: Instant,
}

impl Call<'_> {
    pub(super) fn finish(
        mut self,
        method: &str,
        request_id: u64,
        caller: &str,
        error: Option<&str>,
    ) {
        let mut running = crate::lock(&self.diagnostics.0);
        let finished = Instant::now();
        let counts = running
            .active
            .remove(&self.id.take().expect("running call has an id"))
            .expect("running call is registered")
            .concurrency;
        drop(running);
        let duration = finished - self.queued_at;
        if duration < SLOW_CALL_THRESHOLD {
            return;
        }
        tracing::warn!(
            method,
            request_id,
            caller,
            error,
            duration_ms = duration.as_millis() as u64,
            queue_wait_ms = (self.started - self.queued_at).as_millis() as u64,
            execution_ms = (finished - self.started).as_millis() as u64,
            connection_inflight_at_start = counts.connection_at_start,
            connection_inflight_peak = counts.connection_peak,
            daemon_inflight_at_start = counts.daemon_at_start,
            daemon_inflight_peak = counts.daemon_peak,
            "ws_slow_request"
        );
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            crate::lock(&self.diagnostics.0).active.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_call_releases_its_connection_and_daemon_counts() {
        let diagnostics = CallDiagnostics::default();
        let connection = Arc::new(());
        let survivor = diagnostics.start(connection.clone(), Instant::now());
        let cancelled = diagnostics.start(connection.clone(), Instant::now());
        drop(cancelled);
        let new_call = diagnostics.start(Arc::new(()), Instant::now());
        let running = crate::lock(&diagnostics.0);
        let survivor = &running.active[&survivor.id.expect("running survivor")].concurrency;
        let new_call = &running.active[&new_call.id.expect("new running call")].concurrency;
        assert_eq!(running.active.len(), 2);
        assert_eq!(survivor.connection_peak, 2);
        assert_eq!(survivor.daemon_peak, 2);
        assert_eq!(new_call.connection_at_start, 1);
        assert_eq!(new_call.daemon_at_start, 2);
    }
}
