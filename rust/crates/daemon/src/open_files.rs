//! The limit on open files.

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// macOS starts apps and launchd jobs with 256 open files. The holder uses about six for each
/// Claude agent, so some 40 agents at once ran out, and no agent could start or read its database.
/// macOS refuses more than its own per-process maximum, which is higher than this.
const OPEN_FILES: u64 = 10_240;

/// Raise this process's limit to [`OPEN_FILES`], or as near as the hard limit allows. Never
/// lowers it. What this process starts inherits it.
pub fn raise_limit() -> std::io::Result<()> {
    let now = getrlimit(Resource::Nofile);
    let wanted = now.maximum.map_or(OPEN_FILES, |max| max.min(OPEN_FILES));
    if now.current.is_none_or(|current| current >= wanted) {
        return Ok(());
    }
    setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(wanted),
            maximum: now.maximum,
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "PASEO_TEST_OPEN_FILES";

    /// In a process of its own: the limit is shared by all tests of this one.
    #[test]
    fn a_low_limit_is_raised_and_a_high_one_kept() -> anyhow::Result<()> {
        if let Ok(want) = std::env::var(CHILD) {
            raise_limit()?;
            assert_eq!(getrlimit(Resource::Nofile).current, Some(want.parse()?));
            return Ok(());
        }
        for (limits, want) in [
            ("ulimit -Sn 256", "10240"),
            ("ulimit -Sn 256; ulimit -Hn 2048", "2048"),
            ("ulimit -Sn 12000", "12000"),
        ] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{limits} && exec \"$0\" --exact \"$1\""))
                .arg(std::env::current_exe()?)
                .arg("open_files::tests::a_low_limit_is_raised_and_a_high_one_kept")
                .env(CHILD, want)
                .output()?;
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("1 passed"),
                "{limits}: {text}"
            );
        }
        Ok(())
    }
}
