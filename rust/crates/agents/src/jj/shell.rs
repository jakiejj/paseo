//! Provider shells can rebuild PATH after launch (notably macOS path_helper
//! and Homebrew). Restore precedence before the provider snapshots the shell.
use std::collections::BTreeMap;
use std::path::Path;

const BASH_ENV: &str = r#"if [[ -n ${PASEO_USER_BASH_ENV-} && $PASEO_USER_BASH_ENV != "$BASH_ENV" && -f $PASEO_USER_BASH_ENV ]]; then
  . "$PASEO_USER_BASH_ENV"
fi
if [[ -n ${PASEO_AGENT_SHIMS-} && ${PATH-} != "$PASEO_AGENT_SHIMS:"* ]]; then
  export PATH="$PASEO_AGENT_SHIMS${PATH:+:$PATH}"
fi
"#;

// Startup files can change ZDOTDIR. Remember the user's choice between
// files, leaving the wrapper exported for nested shells.
const ZSH: &str = r#"_paseo_agent_dir=$ZDOTDIR
ZDOTDIR=${PASEO_USER_ZDOTDIR:-$HOME}
if [[ $ZDOTDIR != "$_paseo_agent_dir" && -f "$ZDOTDIR/@FILE@" ]]; then
  . "$ZDOTDIR/@FILE@"
fi
export PASEO_USER_ZDOTDIR="${ZDOTDIR:-$HOME}"
export ZDOTDIR="$_paseo_agent_dir"
unset _paseo_agent_dir
if [[ -n ${PASEO_AGENT_SHIMS-} ]]; then
  path=("$PASEO_AGENT_SHIMS" "${(@)path:#${(b)PASEO_AGENT_SHIMS}}")
  export PATH
fi
"#;

pub(super) fn configure(env: &mut BTreeMap<String, String>, shims: &Path) -> std::io::Result<()> {
    let dir = shims.join(".agent-shell");
    std::fs::create_dir_all(&dir)?;
    let install = |name: &str, body: &str| -> std::io::Result<()> {
        let file = dir.join(name);
        if std::fs::read(&file).is_ok_and(|bytes| bytes == body.as_bytes()) {
            return Ok(());
        }
        let tmp = tempfile::NamedTempFile::new_in(&dir)?;
        std::fs::write(tmp.path(), body)?;
        tmp.persist(file)?;
        Ok(())
    };
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        install(name, &ZSH.replace("@FILE@", name))?;
    }
    install("bash-env", BASH_ENV)?;
    for (key, wrapper) in [
        ("ZDOTDIR", ".agent-shell"),
        ("BASH_ENV", ".agent-shell/bash-env"),
    ] {
        let previous = env.get(key).cloned().or_else(|| std::env::var(key).ok());
        // A daemon started by another agent inherits that agent's wrappers.
        // Sourcing the outer bash-env as the user profile recurses until SIGSEGV.
        if let Some(previous) = previous
            && !Path::new(&previous).ends_with(wrapper)
        {
            env.insert(format!("PASEO_USER_{key}"), previous);
        }
        env.insert(
            key.into(),
            shims.join(wrapper).to_string_lossy().into_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn probe(shell: &str, mode: &str) -> anyhow::Result<()> {
        if !Path::new(shell).is_file() {
            eprintln!("skipping unavailable shell {shell}");
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let shims = tmp.path().join("agent shims");
        let user = tmp.path().join("user profile");
        let other = tmp.path().join("other");
        for dir in [&user, &shims, &other] {
            std::fs::create_dir(dir)?;
        }
        for tool in ["jj", "git"] {
            for dir in [&shims, &other] {
                let path = dir.join(tool);
                std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", "my-bash-env"] {
            std::fs::write(
                user.join(name),
                format!("export LAST_PROFILE={name}\nexport PATH=\"$OTHER:$PATH\"\n"),
            )?;
        }
        let mut env = BTreeMap::from([
            ("HOME".into(), tmp.path().display().to_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("ZDOTDIR".into(), user.display().to_string()),
            (
                "BASH_ENV".into(),
                user.join("my-bash-env").display().to_string(),
            ),
            ("OTHER".into(), other.display().to_string()),
            ("PASEO_AGENT_SHIMS".into(), shims.display().to_string()),
        ]);
        super::super::prepend_path(&mut env, &shims);
        configure(&mut env, &tmp.path().join("outer shims"))?;
        configure(&mut env, &shims)?;
        assert_eq!(
            env["PASEO_USER_BASH_ENV"],
            user.join("my-bash-env").display().to_string()
        );
        assert_eq!(env["PASEO_USER_ZDOTDIR"], user.display().to_string());
        configure(&mut env, &shims)?;
        let out = Command::new(shell)
            .env_clear()
            .envs(env)
            .arg(mode)
            .arg(r#"echo "$LAST_PROFILE"; command -v jj; command -v git; "$0" -c 'command -v jj'"#)
            .arg(shell)
            .output()?;
        let profile = match (shell, mode) {
            ("/bin/bash", _) => "my-bash-env",
            (_, "-c") => ".zshenv",
            _ => ".zlogin",
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout)?,
            format!("{profile}\n{0}/jj\n{0}/git\n{0}/jj\n", shims.display())
        );
        Ok(())
    }

    #[test]
    fn zsh_login_snapshot_and_nested_shell_keep_shims_first() -> anyhow::Result<()> {
        for mode in ["-c", "-lc", "-ilc"] {
            probe("/bin/zsh", mode)?;
        }
        Ok(())
    }

    #[test]
    fn provider_parity_bash_preserves_user_startup_and_restores_shims() -> anyhow::Result<()> {
        probe("/bin/bash", "-c")?;
        probe("/bin/bash", "-lc")
    }
}
