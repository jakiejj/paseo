use std::path::{Path, PathBuf};

pub const SHIM_DIR: &str = "shims";
pub const ENV_AGENT: &str = "PASEO_JJ_AGENT";
pub const ENV_JJ: &str = "PASEO_JJ_REAL";
pub const ENV_GIT: &str = "PASEO_GIT_REAL";
pub const AGENTS_FILE: &str = "paseo-agents";

pub fn workspace_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| d.join(".jj").is_dir())
        .map(Path::to_path_buf)
}

const CREATOR_FILE: &str = "paseo-creator";

pub fn write_creator(root: &Path, agent: &str, home: &Path) -> std::io::Result<()> {
    std::fs::write(
        root.join(".jj").join(CREATOR_FILE),
        serde_json::to_vec(&(agent, home))?,
    )
}

pub fn read_agents(root: &Path) -> Vec<String> {
    let mut ids = local_agents(root);
    if let Ok(bytes) = std::fs::read(root.join(".jj").join(CREATOR_FILE))
        && let Ok((id, home)) = serde_json::from_slice::<(String, PathBuf)>(&bytes)
        && !ids.contains(&id)
        && local_agents(&home).contains(&id)
    {
        ids.push(id);
        ids.sort();
    }
    ids
}

fn local_agents(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join(".jj").join(AGENTS_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

pub fn write_agents(root: &Path, ids: &[String]) -> std::io::Result<()> {
    let dot_jj = root.join(".jj");
    let path = dot_jj.join(AGENTS_FILE);
    if ids.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = dot_jj.join(format!("{AGENTS_FILE}.{}.tmp", std::process::id()));
    let mut text = ids.join("\n");
    text.push('\n');
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

pub fn is_shared(root: &Path) -> bool {
    read_agents(root).len() > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_list_round_trips_and_empties_to_no_file() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        std::fs::create_dir_all(d.path().join(".jj"))?;
        let nested = d.path().join("src/deep");
        std::fs::create_dir_all(&nested)?;
        assert_eq!(workspace_root(&nested).as_deref(), Some(d.path()));

        assert!(read_agents(d.path()).is_empty());
        write_agents(d.path(), &["agt_a".into()])?;
        assert!(!is_shared(d.path()));
        write_agents(d.path(), &["agt_a".into(), "agt_b".into()])?;
        assert_eq!(read_agents(d.path()), vec!["agt_a", "agt_b"]);
        assert!(is_shared(d.path()));
        write_agents(d.path(), &[])?;
        assert!(!d.path().join(".jj").join(AGENTS_FILE).exists());
        write_agents(d.path(), &[])?;
        Ok(())
    }
}
