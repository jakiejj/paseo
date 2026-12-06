//! `paseo daemon install`: a systemd user unit (Linux) or launchd agent (macOS)
//! that runs `paseo daemon run`.

use std::path::{Path, PathBuf};

/// launchd label, also the plist's file stem.
pub const LAUNCHD_LABEL: &str = "sh.paseo.rs.daemon";

/// systemd unit name. Not `paseo`: the TypeScript Paseo installs `paseo.service`.
pub const SYSTEMD_UNIT: &str = "paseo-rs";

/// What the unit needs from the installing shell.
#[derive(Debug, Clone)]
pub struct UnitSpec {
    /// Absolute path of the `paseo` binary.
    pub exe: PathBuf,
    /// `PATH` the daemon (and the agents it starts) runs with.
    pub path_env: String,
    /// `$PASEO_RS_HOME` when set, so the service uses the same home.
    pub paseo_home: Option<PathBuf>,
    /// Where launchd writes stdout/stderr.
    pub log_file: PathBuf,
}

/// The unit file for this OS, where it goes, and how to turn it on.
pub struct Unit {
    pub path: PathBuf,
    pub contents: String,
    pub enable: String,
}

pub fn unit_for_os(spec: &UnitSpec, user_home: &Path) -> anyhow::Result<Unit> {
    if cfg!(target_os = "macos") {
        let path = user_home
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"));
        let enable = format!(
            "launchctl unload {p} 2>/dev/null; launchctl load -w {p}",
            p = path.display()
        );
        Ok(Unit {
            path,
            contents: launchd_plist(spec),
            enable,
        })
    } else if cfg!(target_os = "linux") {
        Ok(Unit {
            path: user_home.join(format!(".config/systemd/user/{SYSTEMD_UNIT}.service")),
            contents: systemd_unit(spec),
            enable: format!(
                "systemctl --user daemon-reload\n\
                 systemctl --user enable --now {SYSTEMD_UNIT}\n\
                 loginctl enable-linger \"$USER\"   # keep it running after logout\n\
                 journalctl --user -u {SYSTEMD_UNIT} -f     # logs"
            ),
        })
    } else {
        anyhow::bail!("daemon install supports Linux (systemd) and macOS (launchd) only")
    }
}

/// Quote one systemd command-line or `Environment=` word.
fn systemd_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

pub fn systemd_unit(spec: &UnitSpec) -> String {
    let mut env = vec![
        format!("Environment={}", systemd_quote("RUST_LOG=info")),
        format!(
            "Environment={}",
            systemd_quote(&format!("PATH={}", spec.path_env))
        ),
    ];
    if let Some(h) = &spec.paseo_home {
        env.push(format!(
            "Environment={}",
            systemd_quote(&format!("PASEO_RS_HOME={}", h.display()))
        ));
    }
    format!(
        "[Unit]\n\
         Description=Paseo daemon (Rust)\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={exe} daemon run\n\
         Restart=on-failure\n\
         # Stopping the daemon leaves the pty-holder running, so terminals survive a restart.\n\
         KillMode=process\n\
         # Agents run in this environment; put keys such as GROQ_API_KEY in the env file.\n\
         {env}\n\
         EnvironmentFile=-%h/.config/paseo-rs/env\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = systemd_quote(&spec.exe.display().to_string()),
        env = env.join("\n"),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn launchd_plist(spec: &UnitSpec) -> String {
    let s = |v: &str| format!("<string>{}</string>", xml_escape(v));
    let mut env = format!("    <key>PATH</key>{}\n", s(&spec.path_env));
    if let Some(h) = &spec.paseo_home {
        env.push_str(&format!(
            "    <key>PASEO_RS_HOME</key>{}\n",
            s(&h.display().to_string())
        ));
    }
    let log = s(&spec.log_file.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>{label}
  <key>ProgramArguments</key>
  <array>
    {exe}
    <string>daemon</string>
    <string>run</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>AbandonProcessGroup</key><true/>
  <key>StandardOutPath</key>{log}
  <key>StandardErrorPath</key>{log}
</dict>
</plist>
"#,
        label = s(LAUNCHD_LABEL),
        exe = s(&spec.exe.display().to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> UnitSpec {
        UnitSpec {
            exe: "/home/me/my bin/paseo".into(),
            path_env: "/usr/bin:/bin".into(),
            paseo_home: Some("/home/me/100%/.paseo-rs".into()),
            log_file: "/home/me/.paseo-rs/daemon.log".into(),
        }
    }

    #[test]
    fn systemd_unit_quotes_paths() {
        let u = systemd_unit(&spec());
        assert!(u.contains("ExecStart=\"/home/me/my bin/paseo\" daemon run\n"));
        assert!(u.contains("Environment=\"PATH=/usr/bin:/bin\"\n"));
        assert!(u.contains("Environment=\"PASEO_RS_HOME=/home/me/100%%/.paseo-rs\"\n"));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn launchd_plist_escapes_xml() {
        let mut sp = spec();
        sp.path_env = "/a&b:/bin".into();
        let p = launchd_plist(&sp);
        assert!(p.contains("<string>/home/me/my bin/paseo</string>"));
        assert!(p.contains("<key>PATH</key><string>/a&amp;b:/bin</string>"));
        assert!(p.contains("<key>PASEO_RS_HOME</key>"));
        assert!(p.contains("<key>Label</key><string>sh.paseo.rs.daemon</string>"));
    }
}
