//! Agents in jj workspaces (docs/jj.md, "Agent integration"): the shim
//! `PATH` and env an adapter starts with, the `.jj/paseo-agents` list the
//! shim reads to tell a shared working copy, and the instruction blocks.
//!
//! Provider-agnostic: every adapter gets the same env and the same text.

#[cfg(unix)]
mod shell;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use paseo_core::{ApiError, ApiResult, Ctx};
use paseo_jj::agents::{ENV_AGENT, ENV_GIT, ENV_JJ, SHIM_DIR, is_shared, write_agents};
use paseo_protocol::types::Workspace;

use paseo_provider::acp::Launch;

/// The jj instructions, sent with the first prompt of each adapter
/// connection. `<bookmark>` becomes the workspace's bookmark.
pub const INSTRUCTIONS: &str = r#"This project uses Jujutsu (jj) instead of git. Your working directory is a jj workspace.

How jj differs: there is no staging area. Every file you change is already part of the
working-copy change (@); jj records it the next time any jj command runs. Changes have a
change id (like kpqxywon) that stays the same when the change is rewritten. Use change ids
rather than commit hashes.

- If shell startup shadows the shims, use `"$PASEO_AGENT_SHIMS/jj"` and
  `"$PASEO_AGENT_SHIMS/git"` directly. Never bypass a missing team command.
- Prefer this checkout for collaborating agents. Use separate jj workspaces for incompatible work.
- Use only Paseo MCP tools for daemon management. If a tool is missing, report
  the limitation. Never use the device CLI, credentials or a terminal workaround.
- Use `workspace_create` for temporary workspaces so Paseo records you
  as the owner. Use `workspace_archive` from the original workspace
  after verifying the work landed and nobody still needs the checkout. Leave blocked
  workspaces for review and report why. Never force cleanup.
- Use the Paseo shim's `jj team status` to see claims, saved snapshots and verification.
  Before editing, run `jj team claim <paths>`. Coordinate overlaps and run `jj team release`
  when done. A claim signals intent and cannot prevent direct file writes.
- Use `jj team save <unique-label>` at handoffs. This captures everyone's tracked edits.
  `jj team recover <agent> <label> <file>` prints one saved file for review. Never redirect
  into the live file. Apply only the edits needed.
- Pick one agent for integrated checks with `jj team verify <recipe>` when paseo-build is available.
- See state: `jj st`, `jj log`, `jj diff`, `jj show <change>`.
- Describe what you are doing: `jj describe -m "<message>"`.
- Finish a piece of work: `jj commit -m "<message>" <paths>`. Name the files you changed.
  The rest stays in @.
- Start the next piece: `jj new`.
- Undo your last jj command: `jj undo`.
- Get the latest trunk: `jj git fetch`, then `jj rebase -o 'trunk()'`.
- Publish: `jj bookmark set <bookmark> -r @-`, then `jj git push -b <bookmark>`. Or use the
  Paseo `jj_git_push` tool, which picks the change for you.
- Before you move the trunk bookmark (`main`), base your change on `main@origin`. Paseo refuses
  a push that moves it backward or sideways, because that drops commits others pushed.
- Conflicts do not stop you. `jj st` lists conflicted changes. To resolve one, run
  `jj new <change>`, fix the conflict markers in the files, then `jj squash`.
- Never run git commands that change anything (commit, add, checkout, switch, reset, stash,
  rebase, merge, pull, push, branch, tag). Read-only git is fine.
- Do not run `jj op restore`, `jj op abandon`, `jj util gc` or `jj workspace ...`; Paseo
  manages those. Ask the user instead."#;

/// Sent on the next prompt while another agent shares the working copy.
pub const SHARED_ADDENDUM: &str = r#"Other agent sessions share this directory and @. Check `jj team status`, claim paths before editing,
and coordinate handoffs. A snapshot can include everyone's edits. Review shared files together.
- Always pass the paths you changed: `jj commit -m "..." <paths>`, `jj squash <paths>`.
- Check `jj st` and `jj diff` before moving @. Preserve other agents' edits and coordinate
  if a move would disrupt their work. The shim blocks `jj abandon @` while sharing.
- Your jj commands wait for the other agent's to finish; that is expected."#;

/// The workspace's `.jj` root, when it is a jj workspace.
pub fn root(ws_path: &Path) -> Option<&Path> {
    ws_path.join(".jj").is_dir().then_some(ws_path)
}

/// [`INSTRUCTIONS`] for `ws`, or `None` outside jj.
pub fn instructions(ws: &Workspace) -> Option<String> {
    root(Path::new(&ws.path))?;
    let bookmark = ws.bookmark.as_deref().unwrap_or("<bookmark>");
    Some(INSTRUCTIONS.replace("<bookmark>", bookmark))
}

/// True while `.jj/paseo-agents` in `ws` lists more than one agent.
pub fn shared(ws: &Workspace) -> bool {
    root(Path::new(&ws.path)).is_some_and(is_shared)
}

/// The shim directory and the real tools, and which agents run where.
pub struct JjAgents {
    shims: PathBuf,
    /// The real jj and git, found on first use with the shims left out.
    tools: tokio::sync::OnceCell<paseo_jj::Tools>,
    /// Live agents and the jj workspace each runs in.
    live: Mutex<HashMap<String, PathBuf>>,
}

impl JjAgents {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            shims: ctx.config.home.join(SHIM_DIR),
            tools: tokio::sync::OnceCell::new(),
            live: Mutex::default(),
        }
    }

    async fn tools(&self) -> &paseo_jj::Tools {
        self.tools
            .get_or_init(|| paseo_jj::Tools::detect_from_env(Some(&self.shims)))
            .await
    }

    /// The version-checked jj, for the daemon's own commands.
    pub async fn jj(&self) -> ApiResult<paseo_jj::Jj> {
        self.tools().await.jj()
    }

    /// Snapshot `ws` (under its working-copy lock) and return its `@`
    /// commit: what a fork starts from, so it carries the source's work.
    pub async fn fork_base(&self, ws: &Workspace) -> ApiResult<String> {
        let path = Path::new(&ws.path);
        if root(path).is_none() {
            return Err(ApiError::failed_precondition(format!(
                "{} is not a jj workspace; run `jj git init --colocate` in the project once",
                ws.path
            )));
        }
        let w = paseo_jj::Workspace::new(self.jj().await?, path, "");
        w.snapshot().await?;
        w.log("@", 1, false)
            .await?
            .into_iter()
            .next()
            .map(|c| c.commit_id)
            .ok_or_else(|| ApiError::internal("jj log -r @ returned nothing"))
    }

    /// Point an adapter for `agent_id` in `ws_path` at the shims: their
    /// directory first on `PATH`, the agent id and the real tools in the
    /// env. Leaves `launch` alone outside jj.
    pub async fn launch_env(&self, ws_path: &Path, agent_id: &str, launch: &mut Launch) {
        if root(ws_path).is_none() {
            return;
        }
        let tools = self.tools().await;
        let env = &mut launch.env;
        env.insert(ENV_AGENT.into(), agent_id.into());
        if let Some(jj) = &tools.jj {
            env.insert(ENV_JJ.into(), jj.path.to_string_lossy().into_owned());
        }
        if let Some(git) = &tools.git {
            env.insert(ENV_GIT.into(), git.path.to_string_lossy().into_owned());
        }
        let shim = if cfg!(windows) { "jj.exe" } else { "jj" };
        // `exists` follows the link: one to a binary that's gone counts as missing.
        if self.shims.join(shim).exists() {
            prepend_path(env, &self.shims);
            env.insert(
                "PASEO_AGENT_SHIMS".into(),
                self.shims.to_string_lossy().into_owned(),
            );
            #[cfg(unix)]
            if let Err(e) = shell::configure(env, &self.shims) {
                tracing::warn!(agent_id, "could not install agent shell startup files: {e}");
            }
        } else {
            // Without the shims the agent's jj runs unlocked, as the user,
            // and may run the commands Paseo owns (`jj workspace forget`).
            tracing::warn!(agent_id, shims = %self.shims.display(), "no working jj shim; the agent runs jj directly");
        }
    }

    /// `agent_id`'s adapter is running in `ws_path`.
    pub fn enter(&self, ws_path: &Path, agent_id: &str) {
        let Some(root) = root(ws_path) else { return };
        let mut live = paseo_core::lock(&self.live);
        live.insert(agent_id.to_string(), root.to_path_buf());
        write(&live, root);
    }

    /// `agent_id`'s adapter stopped.
    pub fn leave(&self, agent_id: &str) {
        let mut live = paseo_core::lock(&self.live);
        if let Some(root) = live.remove(agent_id) {
            write(&live, &root);
        }
    }
}

/// Rewrite `root`'s list from memory, so ids a previous daemon left behind
/// drop out at the next change.
fn write(live: &HashMap<String, PathBuf>, root: &Path) {
    let mut ids: Vec<String> = live
        .iter()
        .filter(|(_, r)| r.as_path() == root)
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    if let Err(e) = write_agents(root, &ids) {
        tracing::warn!("writing {}/.jj/paseo-agents: {e}", root.display());
    }
}

pub(crate) fn prepend_path(env: &mut BTreeMap<String, String>, dir: &Path) {
    let rest = env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(std::env::split_paths(&rest).filter(|p| p != dir));
    if let Ok(joined) = std::env::join_paths(paths) {
        env.insert("PATH".into(), joined.to_string_lossy().into_owned());
    }
}
