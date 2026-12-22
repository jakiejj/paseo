//! `builds.jsonl`: one line per finished pool job.
use crate::{cargo::Units, pool::Pool};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    time::Duration,
};

pub struct Job<'a> {
    pub project: &'a str,
    /// Program name without its directory (`cargo`, `npm`).
    pub tool: &'a str,
    pub subcommand: &'a str,
    pub wait: Duration,
    pub run: Duration,
    pub code: i32,
    pub units: Option<Units>,
    /// The target did not exist before the job. `None` when it is not a Cargo build.
    pub new_target: Option<bool>,
    /// `hit`, `missing`, `no-cow`, `off` or `failed`. `None` when adoption did not apply.
    pub seed: Option<&'static str>,
}

const LIMIT: u64 = 10 * 1024 * 1024;

fn now() -> f64 {
    crate::pool::stamp() as f64 / 1e9
}

fn known(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn append(pool: &Pool, job: &Job) -> io::Result<()> {
    let path = pool.root.join("builds.jsonl");
    if path.try_exists()? && path.metadata()?.len() > LIMIT {
        fs::rename(&path, pool.root.join("builds.jsonl.1"))?;
    }
    let seconds = |d: Duration| (d.as_secs_f64() * 10.).round() / 10.;
    let mut line = json!({
        "at": (now() * 10.).floor() / 10.,
        "project": known(job.project),
        "tool": known(job.tool),
        "subcommand": known(job.subcommand),
        "waitSecs": seconds(job.wait),
        "runSecs": seconds(job.run),
        "code": job.code,
        "workspaceUnits": job.units.as_ref().map(|u| u.workspace),
        "thirdPartyUnits": job.units.as_ref().map(|u| u.third_party),
        "newTarget": job.new_target,
        "seed": job.seed,
    })
    .to_string();
    line.push('\n');
    let mut file = File::options().create(true).append(true).open(path)?;
    if file.write(line.as_bytes())? != line.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short build log write",
        ));
    }
    Ok(())
}

/// Append one line. Never fails the job.
pub fn record(pool: &Pool, job: &Job) {
    if let Err(error) = append(pool, job) {
        eprintln!("build pool: recording job: {error}");
    }
}

/// The `cargo24h` value of `paseo-build status`.
pub fn summary(pool: &Pool) -> Value {
    let end = now();
    let window = end - 86400.0..=end;
    let (mut jobs, mut cached, mut new, mut hits, mut no_cow) = (0, 0, 0, 0, 0);
    let (mut run, mut wait) = (0.0, 0.0);
    for name in ["builds.jsonl.1", "builds.jsonl"] {
        let Ok(file) = File::open(pool.root.join(name)) else {
            continue;
        };
        for bytes in BufReader::new(file).split(b'\n').map_while(Result::ok) {
            let Ok(row) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if row["tool"] != "cargo" || !row["at"].as_f64().is_some_and(|t| window.contains(&t)) {
                continue;
            }
            jobs += 1;
            cached += i32::from(row["workspaceUnits"] == 0);
            new += i32::from(row["newTarget"] == true);
            hits += i32::from(row["seed"] == "hit");
            no_cow += i32::from(row["seed"] == "no-cow");
            run += row["runSecs"].as_f64().unwrap_or_default();
            wait += row["waitSecs"].as_f64().unwrap_or_default();
        }
    }
    json!({"jobs":jobs,"noWorkspaceCompile":cached,"newTargets":new,"seedHits":hits,
        "noCow":no_cow,"runSecs":run.round() as u64,"waitSecs":wait.round() as u64})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job<'static> {
        Job {
            project: "abc",
            tool: "cargo",
            subcommand: "check",
            run: Duration::from_millis(1220),
            wait: Duration::from_millis(370),
            code: 0,
            units: Some(Units {
                workspace: 0,
                third_party: 2,
            }),
            new_target: Some(true),
            seed: Some("hit"),
        }
    }

    #[test]
    fn recent_cargo_jobs_only() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Pool {
            root: tmp.path().into(),
            limits: Default::default(),
        };
        assert_eq!(summary(&pool)["jobs"], 0);
        let path = pool.root.join("builds.jsonl");
        fs::write(
            &path,
            format!("{}\n{{torn\n", json!({"tool":"cargo","at":now()-90000.})),
        )?;
        record(
            &pool,
            &Job {
                tool: "npm",
                ..job()
            },
        );
        record(&pool, &job());
        record(
            &pool,
            &Job {
                seed: Some("no-cow"),
                units: None,
                new_target: None,
                subcommand: "",
                ..job()
            },
        );
        let text = fs::read_to_string(path)?;
        let row: Value = serde_json::from_str(text.lines().next_back().expect("last job"))?;
        assert_eq!(row["waitSecs"], 0.4);
        assert_eq!(row["runSecs"], 1.2);
        assert!(row["workspaceUnits"].is_null() && row["subcommand"].is_null());
        assert_eq!(
            summary(&pool),
            json!({"jobs":2,"noWorkspaceCompile":1,"newTargets":1,"seedHits":1,"noCow":1,"runSecs":2,"waitSecs":1})
        );
        Ok(())
    }

    #[test]
    fn rotation_preserves_both_logs() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Pool {
            root: tmp.path().into(),
            limits: Default::default(),
        };
        fs::write(pool.root.join("builds.jsonl"), vec![b' '; LIMIT as usize])?;
        record(&pool, &job());
        record(&pool, &job());
        for name in ["builds.jsonl", "builds.jsonl.1"] {
            let row: Value = serde_json::from_slice(&fs::read(pool.root.join(name))?)?;
            assert_eq!(row["thirdPartyUnits"], 2);
        }
        assert_eq!(summary(&pool)["jobs"], 2);
        Ok(())
    }
}
