//! Host-owned provider CLI updates. Like the TS ProviderInstallations, a refresh
//! clears a failed operation but losing a subscription never cancels the child.
use super::*;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt};

const OUTPUT_LIMIT: usize = 64 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(25);
const CHECK_CACHE: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum CliUpdateCheck {
    Available { versions: Vec<String> },
    Current,
    Unknown { message: String },
    Error { message: String },
}

impl CliUpdateCheck {
    fn ttl(&self) -> Duration {
        match self {
            Self::Current | Self::Available { .. } => CHECK_CACHE,
            _ => INSPECT_CACHE,
        }
    }
}

// Match release-check.ts. Two distinct prereleases of one release are
// incomparable; in particular "alpha.12" cannot be ordered lexically.
fn compare(installed: &str, latest: &str) -> CliUpdateCheck {
    use paseo_plugin::version::parse_semver_triplet;
    let Some(local) = parse_semver_triplet(installed) else {
        return CliUpdateCheck::Unknown {
            message: "The installed version is not readable".into(),
        };
    };
    let Some(remote) = parse_semver_triplet(latest) else {
        return CliUpdateCheck::Unknown {
            message: format!("Unrecognized release {latest}"),
        };
    };
    let prerelease = |raw: &str, [a, b, c]: [u64; 3]| raw.contains(&format!("{a}.{b}.{c}-"));
    let before = prerelease(installed, local);
    let after = prerelease(latest, remote);
    if local == remote && before && after && installed.trim() != latest.trim() {
        return CliUpdateCheck::Unknown {
            message: format!("Cannot compare {installed} with {latest}"),
        };
    }
    if remote > local || (remote == local && before && !after) {
        CliUpdateCheck::Available {
            versions: vec![latest.trim().into()],
        }
    } else {
        CliUpdateCheck::Current
    }
}

async fn release_url(provider: &str, executable: &Path) -> (String, Option<&'static str>) {
    let resolved = tokio::fs::canonicalize(executable)
        .await
        .unwrap_or_else(|_| executable.to_owned());
    if let Some((_, tail)) = resolved.to_string_lossy().split_once("/Caskroom/")
        && let Some((cask, _)) = tail.split_once('/')
    {
        if cask
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.@+".contains(c))
        {
            return (
                format!("https://formulae.brew.sh/api/cask/{cask}.json"),
                Some("version"),
            );
        }
    }
    if provider == "codex" {
        return (
            "https://api.github.com/repos/openai/codex/releases/latest".into(),
            Some("tag_name"),
        );
    }
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|d| d.join(".claude")));
    let mut channel = "latest";
    if let Some(dir) = dir
        && let Ok(bytes) = tokio::fs::read(dir.join("settings.json")).await
        && let Ok(settings) = serde_json::from_slice::<Value>(&bytes)
    {
        channel = match settings["autoUpdatesChannel"].as_str() {
            Some("stable") => "stable",
            Some("rc") => "rc",
            _ => "latest",
        };
    }
    (
        format!("https://downloads.claude.ai/claude-code-releases/{channel}"),
        None,
    )
}

async fn latest_release(provider: &str, executable: &Path) -> anyhow::Result<String> {
    let (url, field) = release_url(provider, executable).await;
    let response = reqwest::Client::builder()
        .user_agent("paseo")
        .timeout(CHECK_TIMEOUT)
        .build()?
        .get(&url)
        .send()
        .await?
        .error_for_status()?;
    let Some(field) = field else {
        return Ok(response.text().await?.trim().into());
    };
    let data: Value = response.json().await?;
    let version = data[field]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("{url} has no {field}"))?;
    Ok(version
        .strip_prefix("rust-v")
        .unwrap_or(version)
        .to_string())
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct CliUpdateOutput {
    #[serde(rename = "type")]
    stream: OutputStream,
    text: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum CliUpdateState {
    Running,
    Succeeded { finished_at: i64, message: String },
    Failed { finished_at: i64, message: String },
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct CliUpdate {
    id: String,
    started_at: i64,
    state: CliUpdateState,
    output: VecDeque<CliUpdateOutput>,
    truncated: bool,
    #[serde(skip)]
    bytes: usize,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
pub(crate) struct CliUpdateSnapshot {
    update: Option<CliUpdate>,
}

type CachedCheck = Option<(Instant, String, CliUpdateCheck)>;

#[derive(Default)]
pub(super) struct Lane {
    check: tokio::sync::Mutex<CachedCheck>,
    state: watch::Sender<CliUpdateSnapshot>,
}

impl Lane {
    async fn check(
        &self,
        version: String,
        refresh: bool,
        lookup: impl Future<Output = anyhow::Result<String>>,
    ) -> CliUpdateCheck {
        let now = Instant::now();
        let mut cached = self.check.lock().await;
        if let Some((at, key, check)) = &*cached
            && key == &version
            && (*at >= now || (!refresh && at.elapsed() < check.ttl()))
        {
            return check.clone();
        }
        let check = match tokio::time::timeout(CHECK_TIMEOUT, lookup).await {
            Ok(Ok(latest)) => compare(&version, &latest),
            Ok(Err(error)) => CliUpdateCheck::Error {
                message: error.to_string(),
            },
            Err(_) => CliUpdateCheck::Error {
                message: "Update check timed out".into(),
            },
        };
        *cached = Some((Instant::now(), version, check.clone()));
        check
    }

    fn clear_failure(&self) {
        self.state.send_if_modified(|snapshot| {
            if matches!(
                snapshot.update.as_ref().map(|u| &u.state),
                Some(CliUpdateState::Failed { .. })
            ) {
                snapshot.update = None;
                true
            } else {
                false
            }
        });
    }

    fn append(&self, stream: OutputStream, text: String) {
        self.state.send_modify(|snapshot| {
            let Some(update) = &mut snapshot.update else {
                return;
            };
            update.bytes += text.len();
            update.output.push_back(CliUpdateOutput { stream, text });
            while update.bytes > OUTPUT_LIMIT {
                let Some(first) = update.output.pop_front() else {
                    break;
                };
                update.bytes -= first.text.len();
                update.truncated = true;
            }
        });
    }

    async fn capture(
        &self,
        mut reader: impl AsyncRead + Unpin,
        stream: OutputStream,
    ) -> std::io::Result<()> {
        let mut buf = [0; 4096];
        let mut pending = 0;
        loop {
            let n = reader.read(&mut buf[pending..]).await?;
            let len = n + pending;
            if len == 0 {
                return Ok(());
            }
            // Carry an incomplete UTF-8 character across pipe reads.
            let end = match std::str::from_utf8(&buf[..len]) {
                Err(e) if e.error_len().is_none() && n > 0 => e.valid_up_to(),
                _ => len,
            };
            if end > 0 {
                self.append(
                    stream.clone(),
                    String::from_utf8_lossy(&buf[..end]).into_owned(),
                );
            }
            buf.copy_within(end..len, 0);
            pending = len - end;
        }
    }

    async fn run(&self, exe: &Path, stop: CancellationToken) -> anyhow::Result<()> {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new(exe)
            .arg("update")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let run = async {
            let (status, _, _) = tokio::try_join!(
                child.wait(),
                self.capture(stdout, OutputStream::Stdout),
                self.capture(stderr, OutputStream::Stderr)
            )?;
            anyhow::ensure!(
                status.success(),
                "{} update failed ({status})",
                exe.display()
            );
            Ok(())
        };
        tokio::select! {
            result = run => result,
            _ = stop.cancelled() => anyhow::bail!("The daemon is stopping"),
        }
    }
}

impl Lane {
    fn begin(&self) -> (CliUpdate, bool) {
        let mut selected = None;
        self.state.send_if_modified(|snapshot| {
            if let Some(update) = &snapshot.update
                && matches!(update.state, CliUpdateState::Running)
            {
                selected = Some((update.clone(), false));
                return false;
            }
            let fresh = CliUpdate {
                id: new_id("update"),
                started_at: now_ms(),
                state: CliUpdateState::Running,
                output: VecDeque::new(),
                bytes: 0,
                truncated: false,
            };
            selected = Some((fresh.clone(), true));
            snapshot.update = Some(fresh);
            true
        });
        selected.expect("selected an update under the watch lock")
    }

    fn finish(&self, name: &str, result: &anyhow::Result<()>) {
        self.state.send_modify(|snapshot| {
            let Some(update) = &mut snapshot.update else {return};
            let finished_at = now_ms();
            update.state = match result {
                Ok(()) => CliUpdateState::Succeeded {
                    finished_at,
                    message:format!("{name} is updated. New agents use the new version; running agents keep theirs until restarted."),
                },
                Err(error) => CliUpdateState::Failed {finished_at,message:error.to_string()},
            };
        });
    }
}

impl CliInspections {
    fn updates(&self, provider: &str) -> Option<Arc<Lane>> {
        provider_cli(provider).filter(|(_, supported)| *supported)?;
        Some(
            paseo_core::lock(&self.updates)
                .entry(provider.into())
                .or_default()
                .clone(),
        )
    }

    pub(super) fn clear_failed_update(&self, provider: &str) {
        if let Some(lane) = self.updates(provider) {
            lane.clear_failure();
        }
    }
}

impl Agents {
    pub(crate) fn subscribe_cli_updates(
        &self,
        provider: &str,
    ) -> ApiResult<paseo_core::Subscription> {
        let lane = self
            .installations
            .updates(provider)
            .ok_or_else(|| ApiError::unsupported("provider has no built-in updater"))?;
        watch_subscription(lane.state.subscribe())
    }

    pub(crate) async fn check_cli_updates(
        &self,
        provider: &str,
        refresh: bool,
    ) -> ApiResult<CliUpdateCheck> {
        let lane = self
            .installations
            .updates(provider)
            .ok_or_else(|| ApiError::unsupported("provider has no built-in updater"))?;
        let (command, _) = provider_cli(provider).expect("provider has a CLI");
        let inspection = self.inspect_provider_cli(provider, refresh).await;
        let version = match inspection.inspection {
            Some(CliInspection::Installed {
                version: Some(version),
            }) => version,
            Some(CliInspection::Installed { version: None }) => {
                return Ok(CliUpdateCheck::Unknown {
                    message: "The installed version is not readable".into(),
                });
            }
            Some(CliInspection::Error { message }) => return Ok(CliUpdateCheck::Error { message }),
            _ => {
                return Ok(CliUpdateCheck::Unknown {
                    message: "Not installed".into(),
                });
            }
        };
        let exe =
            crate::acp::which(command).ok_or_else(|| ApiError::unavailable("Not installed"))?;
        Ok(lane
            .check(version, refresh, latest_release(provider, &exe))
            .await)
    }

    pub(crate) async fn start_cli_update(
        self: &Arc<Self>,
        provider: String,
        wait: bool,
    ) -> ApiResult<CliUpdate> {
        let lane = self
            .installations
            .updates(&provider)
            .ok_or_else(|| ApiError::unsupported("provider has no built-in updater"))?;
        let (command, _) = provider_cli(&provider).expect("provider has a CLI");
        let (initial, started) = lane.begin();
        if !started {
            if wait {
                return Err(ApiError::conflict(format!(
                    "{command} update is already running"
                )));
            }
            return Ok(initial);
        }
        let agents = self.clone();
        let task = tokio::spawn(async move {
            let result = match crate::acp::which(command) {
                Some(exe) if wait => match tokio::time::timeout(
                    Duration::from_secs(180),
                    lane.run(&exe, agents.ctx.cancel.clone()),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("{command} update timed out")),
                },
                Some(exe) => lane.run(&exe, agents.ctx.cancel.clone()).await,
                None => Err(anyhow::anyhow!("{command} is not on the host PATH")),
            };
            agents.installations.clear(&provider).await;
            *lane.check.lock().await = None;
            lane.finish(
                if provider == "codex" {
                    "Codex"
                } else {
                    "Claude Code"
                },
                &result,
            );
            if result.is_ok() {
                tokio::spawn(async move {
                    if let Err(error) = agents.refresh_catalog(provider.clone()).await {
                        tracing::warn!(%provider, %error, "Provider refresh after update failed");
                    }
                });
            }
            result
        });
        // Previous clients wait for completion and expect an RPC error on failure.
        if wait {
            task.await
                .map_err(internal)?
                .map_err(|e| ApiError::unavailable(e.to_string()))?;
        }
        Ok(initial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checks_compare_the_installed_release_and_share_results() {
        let lane = Lane::default();
        let result = lane
            .check("1.0.0".into(), false, async { Ok("1.1.0".into()) })
            .await;
        assert_eq!(
            result,
            CliUpdateCheck::Available {
                versions: vec!["1.1.0".into()]
            }
        );
        assert_eq!(
            lane.check("1.0.0".into(), false, async { panic!("cached") })
                .await,
            result
        );
        assert_eq!(
            lane.check("1.1.0".into(), false, async { Ok("1.1.0".into()) })
                .await,
            CliUpdateCheck::Current
        );
        assert!(matches!(
            lane.check("1.1.0".into(), true, async { anyhow::bail!("offline") })
                .await,
            CliUpdateCheck::Error { .. }
        ));
        assert!(matches!(
            compare("1.2.3-beta.2", "1.2.3-beta.3"),
            CliUpdateCheck::Unknown { .. }
        ));
        assert!(matches!(
            compare("1.2.3-beta.2", "1.2.3"),
            CliUpdateCheck::Available { .. }
        ));
        assert_eq!(
            release_url("codex", Path::new("/opt/Caskroom/codex/1/codex"))
                .await
                .0,
            "https://formulae.brew.sh/api/cask/codex.json"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observes_one_update_with_output_and_retains_failure_until_refresh()
    -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let cli = dir.path().join("fake");
        std::fs::write(
            &cli,
            "#!/bin/sh\ntest \"$1\" = update || exit 9\necho starting\necho failed >&2\nexit 2\n",
        )?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))?;
        let lane = Lane::default();
        let mut sub = watch_subscription(lane.state.subscribe())?;
        assert_eq!(sub.snapshot.take(), Some(json!({"update":null})));
        let (first, started) = lane.begin();
        assert!(started);
        let (same, started) = lane.begin();
        assert!(!started);
        assert_eq!(first.id, same.id);
        lane.clear_failure();
        let Some(SubEvent::Delta { delta, .. }) = sub.events.next().await else {
            panic!("missing running update")
        };
        assert_eq!(delta["update"]["state"]["status"], "running");
        let result = lane.run(&cli, CancellationToken::new()).await;
        assert!(result.is_err());
        lane.finish("Fake", &result);
        let snapshot = watch_subscription(lane.state.subscribe())?
            .snapshot
            .unwrap();
        assert_eq!(snapshot["update"]["state"]["status"], "failed");
        let output = snapshot["update"]["output"].as_array().unwrap();
        assert!(
            output
                .iter()
                .any(|o| o["type"] == "stdout" && o["text"] == "starting\n")
        );
        assert!(
            output
                .iter()
                .any(|o| o["type"] == "stderr" && o["text"] == "failed\n")
        );
        lane.clear_failure();
        assert!(lane.state.borrow().update.is_none());
        assert!(lane.begin().1);
        for _ in 0..32 {
            lane.append(OutputStream::Stdout, "x".repeat(4096));
        }
        std::fs::write(
            &cli,
            "#!/bin/sh\ntest \"$1\" = update || exit 9\necho done\n",
        )?;
        let result = lane.run(&cli, CancellationToken::new()).await;
        result.as_ref().expect("fake successful update");
        lane.finish("Fake", &result);
        let snapshot = watch_subscription(lane.state.subscribe())?
            .snapshot
            .unwrap();
        assert_eq!(snapshot["update"]["state"]["status"], "succeeded");
        assert_eq!(snapshot["update"]["truncated"], true);
        let retained = snapshot["update"]["output"].as_array().unwrap();
        assert_eq!(retained.len(), 16);
        assert_eq!(retained.last().unwrap()["text"], "done\n");
        Ok(())
    }
}
