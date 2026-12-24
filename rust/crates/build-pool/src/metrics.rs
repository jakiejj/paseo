// TEMP(build-metrics): remove after 2027-01-06
//! One invocation, scoped to the scheduling future so concurrent callers cannot mix rows.
use crate::{Pool, Step, digest};
use nix::sys::resource::{UsageWho, getrusage};
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs,
    io::Read,
    os::unix::{fs::OpenOptionsExt, process::ExitStatusExt},
    process::ExitStatus,
    time::Instant,
};

tokio::task_local! { static JOB: RefCell<Metrics>; }

#[derive(Default)]
struct Metrics {
    recipe: Option<String>,
    revision: Option<String>,
    light: bool,
    step: Option<usize>,
    input: Option<String>,
    queued: Option<usize>,
    admitted: Option<usize>,
    since: Option<Instant>,
    cause: &'static str,
    waits: std::collections::BTreeMap<&'static str, f64>,
    before: Option<u64>,
    signal: Option<i32>,
    interrupted: bool,
}

pub async fn scope<T>(future: impl Future<Output = T>) -> T {
    if std::env::var_os("PASEO_BUILD_METRICS").is_some_and(|v| v == "0") {
        return future.await;
    }
    JOB.scope(RefCell::default(), future).await
}

fn update(f: impl FnOnce(&mut Metrics)) {
    let _ = JOB.try_with(|cell| {
        if let Ok(mut m) = cell.try_borrow_mut() {
            f(&mut m)
        }
    });
}

pub fn recipe(name: &str, rev: &str, light: bool) {
    update(|m| {
        m.recipe = Some(name.into());
        m.revision = Some(rev.into());
        m.light = light;
    });
}

pub fn step(step: &Step) {
    update(|m| {
        m.step = Some(m.step.map_or(0, |i| i + 1));
        m.input = Some(digest(
            m.revision.iter().chain([&step.dir]).chain(&step.cmd),
        ));
    });
}

// Never probe locks (even momentarily taking a free permit changes admission).
// Owner files survive release. Count live supervisors, excluding our own lease.
fn busy(pool: &Pool) -> Option<usize> {
    let mut count = 0;
    for i in 0..pool.limits.heavy {
        let path = pool.root.join(format!("heavy-{i}/owner"));
        let file = match fs::File::options()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let mut owner = String::new();
        file.take(64).read_to_string(&mut owner).ok()?;
        let raw = owner.split_once('-')?.0.parse::<i32>().ok()?;
        if raw <= 1 {
            return None;
        }
        let pid = Pid::from_raw(raw)?;
        if pid.as_raw_pid() as u32 != std::process::id() && test_kill_process(pid).is_ok() {
            count += 1;
        }
    }
    Some(count)
}

impl Metrics {
    fn tick(&mut self, cause: &'static str) {
        let now = Instant::now();
        if let Some(start) = self.since.replace(now) {
            *self.waits.entry(self.cause).or_default() += now.duration_since(start).as_secs_f64();
        }
        self.cause = cause;
    }

    fn fields(&mut self, joined: bool) -> Value {
        let peak = self.before.and_then(|old| rss().filter(|&v| v > old));
        let waits = std::mem::take(&mut self.waits);
        let secs =
            |key: &str| (waits.get(key).copied().unwrap_or_default() * 1000.).round() / 1000.;
        json!({
            "mode": if self.recipe.is_some() {"run"} else {"exec"},
            "class": if self.light {"light"} else {"heavy"},
            "recipe":self.recipe, "step":self.step, "revision":self.revision, "inputId":self.input,
            "heavyBusyQueued":self.queued, "heavyBusyAdmitted":self.admitted,
            "waitSecs":{"heavy":secs("heavy"),"slot":secs("slot"),"memory":secs("memory floor"),
                "disk":secs("disk floor"),"queue":secs("queued"),"shared":secs("shared"),"other":secs("other")},
            "joined":joined, "largestProcessRssBytes":peak, "signal":self.signal,
            "supervisorInterrupted":self.interrupted,
            "turboHits":null, "turboTasks":null
        })
    }
}

pub fn blocked(reason: &'static str) {
    update(|m| m.tick(reason));
}

pub fn queued(pool: &Pool) {
    update(|m| {
        m.tick("other");
        m.queued = busy(pool);
    });
}

pub fn admitted(pool: &Pool) {
    update(|m| {
        m.tick("other");
        m.since = None;
        m.admitted = busy(pool);
    });
}

// RUSAGE_CHILDREN is a lifetime high-water mark. Only a new maximum is
// attributable to this command. Never copy a previous step's peak.
fn rss() -> Option<u64> {
    let raw = u64::try_from(getrusage(UsageWho::RUSAGE_CHILDREN).ok()?.max_rss()).ok()?;
    if cfg!(target_os = "linux") {
        raw.checked_mul(1024)
    } else if cfg!(target_os = "macos") {
        Some(raw)
    } else {
        None
    }
}

pub fn starting() {
    update(|m| m.before = rss());
}

pub fn ended(status: ExitStatus, interrupted: bool) {
    update(|m| {
        m.signal = status.signal();
        m.interrupted = interrupted;
    });
}

pub fn attach(row: &mut Value) {
    update(|m| {
        // A failed cache helper can be followed by a successful job.
        if row["code"] == 0 {
            m.signal = None;
            m.interrupted = false;
        }
        row["metrics"] = m.fields(false);
    });
}

pub fn joined(pool: &Pool) {
    update(|m| {
        m.tick("other");
        let row = json!({"at":crate::pool::stamp() as f64 / 1e9,"metrics":m.fields(true)});
        let _ = crate::builds::append_line(&pool.root, "builds.jsonl", &row);
    });
}
