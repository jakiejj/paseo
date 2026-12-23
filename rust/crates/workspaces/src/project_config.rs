//! The editor sees the repo file, never the host's overrides. Saving it does
//! not grant trust. Execution still checks the hash of the gated sections.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use paseo_core::Permission;
use paseo_core::{
    ApiResult, MethodOpts, Registry, Req, fsutil::temp_path, internal,
    project_config::PROJECT_CONFIG,
};
use schemars::JsonSchema;
use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table, TableLike, ser::ValueSerializer};

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(untagged)]
enum EditorCommands {
    Single(String),
    Many(Vec<String>),
}

impl Default for EditorCommands {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl EditorCommands {
    fn normalized(self) -> Vec<String> {
        match self {
            Self::Single(text) => vec![text],
            Self::Many(list) => list,
        }
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect()
    }
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
struct EditorWorktree {
    #[serde(default)]
    setup: EditorCommands,
    #[serde(default)]
    teardown: EditorCommands,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
struct EditableProjectConfig {
    #[serde(default)]
    worktree: EditorWorktree,
    #[serde(default)]
    scripts: BTreeMap<String, BTreeMap<String, Value>>,
}

use crate::{fileops, files, resolve_file_target};

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ReadProjectConfigParams {
    request_id: String,
    repo_root: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct WriteProjectConfigParams {
    request_id: String,
    repo_root: String,
    config: EditableProjectConfig,
    expected_revision: Option<ProjectConfigRevision>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ProjectConfigRevision {
    mtime_ms: i64,
    size: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
enum ProjectConfigError {
    ProjectNotFound,
    InvalidProjectConfig,
    WriteFailed,
    StaleProjectConfig {
        #[serde(rename = "currentRevision")]
        current_revision: Option<ProjectConfigRevision>,
    },
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ProjectConfigResult {
    request_id: String,
    repo_root: String,
    ok: bool,
    #[serde(flatten)]
    result: ProjectConfigOutcome,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum ProjectConfigOutcome {
    Success {
        config: Option<EditableProjectConfig>,
        revision: Option<ProjectConfigRevision>,
    },
    Failure {
        error: ProjectConfigError,
    },
}

type SettingsResult<T> = Result<T, ProjectConfigError>;
type Edit = (EditableProjectConfig, Option<ProjectConfigRevision>);

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "project.config.read",
        MethodOpts::client("Read editable project settings and their file revision")
            .permission(Permission::WorkspaceRead),
        |req, p: ReadProjectConfigParams| async move {
            handle(req, p.request_id, p.repo_root, None).await
        },
    );
    reg.method(
        "project.config.write",
        MethodOpts::client("Save editable project settings if the revision still matches")
            .permission(Permission::WorkspaceWrite),
        |req, p: WriteProjectConfigParams| async move {
            handle(
                req,
                p.request_id,
                p.repo_root,
                Some((p.config, p.expected_revision)),
            )
            .await
        },
    );
}

async fn handle(
    req: Req,
    request_id: String,
    repo_root: String,
    edit: Option<Edit>,
) -> ApiResult<ProjectConfigResult> {
    let result = match resolve_file_target(
        &req.ctx,
        &req.caller,
        None,
        Some(&repo_root),
        PROJECT_CONFIG,
    )
    .await
    {
        // As in TS, settings belong to known projects, not to any host directory.
        Ok((workspace, rel)) if workspace.id.is_some() => {
            let updated = edit.is_some();
            let path = workspace.path.clone();
            let result =
                tokio::task::spawn_blocking(move || access(Path::new(&workspace.path), &rel, edit))
                    .await
                    .map_err(internal)?;
            if updated && result.is_ok() {
                req.ctx.events.emit(
                    "project.config.changed",
                    serde_json::json!(paseo_core::project_config::trust_key(Path::new(&path))),
                );
            }
            result
        }
        _ => Err(ProjectConfigError::ProjectNotFound),
    };
    Ok(ProjectConfigResult {
        request_id,
        repo_root,
        ok: result.is_ok(),
        result: match result {
            Ok((config, revision)) => ProjectConfigOutcome::Success { config, revision },
            Err(error) => ProjectConfigOutcome::Failure { error },
        },
    })
}

use ProjectConfigError::{InvalidProjectConfig, StaleProjectConfig, WriteFailed};

fn revision(path: &Path) -> SettingsResult<Option<ProjectConfigRevision>> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(ProjectConfigRevision {
            mtime_ms: files::mtime_ms(&meta),
            size: meta.len(),
        })),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(WriteFailed),
    }
}

fn editable(doc: &DocumentMut) -> SettingsResult<EditableProjectConfig> {
    let worktree = doc.get("worktree").and_then(Item::as_table_like);
    let commands = |key: &str| {
        let value = worktree.and_then(|t| t.get(key));
        let list = match value {
            Some(v) if v.is_str() => v.as_str().into_iter().collect(),
            Some(v) if v.is_array() => v
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(toml_edit::Value::as_str)
                .collect(),
            _ => Vec::new(),
        };
        EditorCommands::Many(
            list.into_iter()
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .collect(),
        )
    };
    let mut scripts = BTreeMap::new();
    if let Some(entries) = doc.get("scripts") {
        for (name, item) in entries.as_table_like().ok_or(InvalidProjectConfig)?.iter() {
            let detail = if let Some(command) = item.as_str() {
                BTreeMap::from([("command".to_owned(), Value::from(command))])
            } else {
                let value = item
                    .clone()
                    .into_value()
                    .map_err(|_| InvalidProjectConfig)?;
                BTreeMap::deserialize(value.into_deserializer())
                    .map_err(|_| InvalidProjectConfig)?
            };
            scripts.insert(name.to_owned(), detail);
        }
    }
    Ok(EditableProjectConfig {
        worktree: EditorWorktree {
            setup: commands("setup"),
            teardown: commands("teardown"),
        },
        scripts,
    })
}

fn section<'a>(doc: &'a mut DocumentMut, name: &str) -> SettingsResult<&'a mut dyn TableLike> {
    doc.as_table_mut()
        .entry(name)
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(InvalidProjectConfig)
}

// Updating existing values in place keeps key order, quoting and inline comments.
fn replace(table: &mut dyn TableLike, key: &str, mut value: toml_edit::Value) {
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        table.insert(key, Item::Value(value));
    }
}

fn apply(doc: &mut DocumentMut, config: EditableProjectConfig) -> SettingsResult<()> {
    let hooks = section(doc, "worktree")?;
    for (key, commands) in [
        ("setup", config.worktree.setup),
        ("teardown", config.worktree.teardown),
    ] {
        let value = commands
            .normalized()
            .serialize(ValueSerializer::new())
            .map_err(|_| InvalidProjectConfig)?;
        replace(hooks, key, value);
    }
    let scripts = section(doc, "scripts")?;
    let mut wanted = config.scripts;
    wanted.retain(|_, entry| {
        entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|cmd| !cmd.trim().is_empty())
    });
    let removed: Vec<_> = scripts
        .iter()
        .filter(|(key, _)| !wanted.contains_key(*key))
        .map(|(key, _)| key.to_owned())
        .collect();
    for key in removed {
        scripts.remove(&key);
    }
    for (name, mut detail) in wanted {
        detail.remove("type");
        detail.remove("port");
        if let Some(table) = scripts.get_mut(&name).and_then(Item::as_table_like_mut) {
            for (key, value) in detail {
                replace(
                    table,
                    &key,
                    value
                        .serialize(ValueSerializer::new())
                        .map_err(|_| InvalidProjectConfig)?,
                );
            }
        } else {
            let value = if detail.len() == 1 {
                detail["command"].serialize(ValueSerializer::new())
            } else {
                detail.serialize(ValueSerializer::new())
            };
            replace(scripts, &name, value.map_err(|_| InvalidProjectConfig)?);
        }
    }
    Ok(())
}

fn access(
    root: &Path,
    rel: &str,
    edit: Option<Edit>,
) -> SettingsResult<(Option<EditableProjectConfig>, Option<ProjectConfigRevision>)> {
    let _guard = fileops::fs_lock();
    let (_, path) = fileops::resolve_target(root, rel).map_err(|_| WriteFailed)?;
    let current = revision(&path)?;
    if let Some((_, expected)) = &edit
        && current != *expected
    {
        return Err(StaleProjectConfig {
            current_revision: current,
        });
    }
    let mut table = match current {
        None if edit.is_none() => return Ok((None, None)),
        None => DocumentMut::new(),
        Some(rev) if rev.size > files::READ_CAP => return Err(InvalidProjectConfig),
        Some(_) => fs::read_to_string(&path)
            .map_err(|_| InvalidProjectConfig)?
            .parse::<DocumentMut>()
            .map_err(|_| InvalidProjectConfig)?,
    };
    let Some((config, expected)) = edit else {
        return Ok((Some(editable(&table)?), current));
    };
    apply(&mut table, config)?;
    let text = table.to_string();
    if text.len() as u64 > fileops::WRITE_CAP {
        return Err(WriteFailed);
    }
    let updated = editable(&table)?;
    let created = fileops::make_parent(&path).map_err(|_| WriteFailed)?;
    let tmp = temp_path(&path);
    let result = (|| {
        let mut f = fs::File::create_new(&tmp).map_err(|_| WriteFailed)?;
        f.write_all(text.as_bytes()).map_err(|_| WriteFailed)?;
        // Even a same-size edit inside one clock tick must retire the old revision.
        if let Some(old) = expected
            && files::mtime_ms(&f.metadata().map_err(|_| WriteFailed)?) <= old.mtime_ms
        {
            let later = UNIX_EPOCH + Duration::from_millis(old.mtime_ms as u64 + 1);
            f.set_modified(later).map_err(|_| WriteFailed)?;
        }
        drop(f);
        let next = revision(&tmp)?;
        let current_revision = revision(&path)?;
        if current_revision != expected {
            return Err(StaleProjectConfig { current_revision });
        }
        if fileops::commit(&tmp, &path, expected.is_some()).is_err() {
            let current_revision = revision(&path)?;
            if current_revision != expected {
                return Err(StaleProjectConfig { current_revision });
            }
            return Err(WriteFailed);
        }
        Ok((Some(updated), next))
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
        fileops::remove_created(&created);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(command: &str) -> EditableProjectConfig {
        serde_json::from_value(json!({"worktree":{"setup":"npm ci"},"scripts":{"dev":{"command":command,"type":"service","port":3000}}})).expect("editor config")
    }

    #[test]
    fn edits_keep_unrelated_toml_and_compare_the_entire_revision() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        let path = root.join(PROJECT_CONFIG);
        assert_eq!(
            access(root, PROJECT_CONFIG, None).expect("missing"),
            (None, None)
        );
        fs::create_dir(root.join(".paseo")).expect("settings dir");
        fs::write(
            &path,
            "[mcp.db]\ncommand='db'\n[worktree]\ncustom=true\n[scripts]\nold='one'\n",
        )
        .expect("seed");
        let (read, old) = access(root, PROJECT_CONFIG, None).expect("read");
        assert_eq!(read.expect("config").scripts["old"]["command"], "one");
        let mut wrong = old.expect("revision");
        wrong.size += 1;
        assert!(
            matches!(access(root,PROJECT_CONFIG,Some((settings("bad"),Some(wrong)))), Err(StaleProjectConfig{current_revision}) if current_revision==old)
        );
        let (updated, next) =
            access(root, PROJECT_CONFIG, Some((settings("npm run dev"), old))).expect("write");
        let expected = json!({"worktree":{"setup":["npm ci"],"teardown":[]},"scripts":{"dev":{"command":"npm run dev"}}});
        assert_eq!(serde_json::to_value(&updated).expect("json"), expected);
        assert_eq!(
            access(root, PROJECT_CONFIG, None).expect("reread"),
            (updated, next)
        );
        let text = fs::read_to_string(&path).expect("settings");
        let table: toml::Table = toml::from_str(&text).expect("table");
        assert_eq!(table["mcp"]["db"]["command"].as_str(), Some("db"));
        assert_eq!(table["worktree"]["custom"].as_bool(), Some(true));
        assert!(
            matches!(access(root,PROJECT_CONFIG,Some((settings("bad"),old))), Err(StaleProjectConfig{current_revision}) if current_revision==next)
        );
        fs::remove_file(&path).expect("delete");
        assert!(matches!(
            access(root, PROJECT_CONFIG, Some((settings("bad"), next))),
            Err(StaleProjectConfig {
                current_revision: None
            })
        ));
    }

    #[test]
    fn exactly_one_writer_can_use_the_same_revision() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        for _ in 0..2 {
            let (_, revision) = access(root, PROJECT_CONFIG, None).expect("read");
            let write = |cmd| access(root, PROJECT_CONFIG, Some((settings(cmd), revision)));
            std::thread::scope(|scope| {
                let first = scope.spawn(|| write("one"));
                let second = write("two");
                let results = [first.join().expect("writer"), second];
                assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
                assert!(results.iter().any(|r| matches!(
                    r,
                    Err(StaleProjectConfig {
                        current_revision: Some(_)
                    })
                )));
            });
        }
    }

    #[test]
    fn malformed_settings_are_never_overwritten() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        let path = root.join(PROJECT_CONFIG);
        fs::create_dir(root.join(".paseo")).expect("settings dir");
        fs::write(&path, "[bad").expect("seed");
        assert!(matches!(
            access(root, PROJECT_CONFIG, None),
            Err(InvalidProjectConfig)
        ));
        assert!(matches!(
            access(
                root,
                PROJECT_CONFIG,
                Some((settings("dev"), revision(&path).expect("rev")))
            ),
            Err(InvalidProjectConfig)
        ));
        assert_eq!(fs::read_to_string(path).expect("file"), "[bad");
    }

    #[tokio::test]
    async fn client_edits_require_fresh_trust() -> anyhow::Result<()> {
        use crate::tests::common::{Setup, agent};
        use paseo_core::project_config::{load_trusted, set_trust};
        let e = Setup {
            git: false,
            jj: false,
            ..Default::default()
        }
        .build()
        .await?;
        let get = json!({"repoRoot":e.repo,"requestId":"read"});
        let missing = e.call("project.config.read", get.clone()).await?;
        assert_eq!(missing["error"]["code"], "project_not_found");
        let (_, id) = e.open().await?;
        let edit = |cmd: &str, revision: Value| json!({"repoRoot":e.repo,"requestId":"save","config":settings(cmd),"expectedRevision":revision});
        let first = e
            .call("project.config.write", edit("one", Value::Null))
            .await?;
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["requestId"], "save");
        assert!(first["revision"]["mtimeMs"].is_number());
        assert!(
            e.call_as(agent(&e, "agent", &id), "project.config.read", get.clone())
                .await
                .is_err()
        );
        assert!(
            e.call_as(
                agent(&e, "agent", &id),
                "project.config.write",
                edit("bad", first["revision"].clone())
            )
            .await
            .is_err()
        );
        set_trust(&e.ctx, &e.repo, false).await?;
        assert!(load_trusted(&e.ctx, &e.repo).await?.skipped.is_empty());
        let saved = e
            .call(
                "project.config.write",
                edit("two", first["revision"].clone()),
            )
            .await?;
        assert_eq!(saved["ok"], true);
        assert!(!load_trusted(&e.ctx, &e.repo).await?.skipped.is_empty());
        let read = e.call("project.config.read", get).await?;
        assert_eq!(read["config"]["scripts"]["dev"]["command"], "two");
        let stale = e
            .call(
                "project.config.write",
                edit("bad", first["revision"].clone()),
            )
            .await?;
        assert_eq!(
            stale["error"],
            json!({"code":"stale_project_config","currentRevision":read["revision"]})
        );
        Ok(())
    }

    #[test]
    fn script_order_and_comments_survive_an_edit() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        fs::create_dir(root.join(".paseo")).expect("settings dir");
        let path = root.join(PROJECT_CONFIG);
        fs::write(&path,"# user settings\n[scripts]\nzeta = 'first' # keep this\nalpha = 'second'\n[scripts.last]\ncommand = 'end'\n[extra]\nname = 'kept' # private\n").expect("seed");
        let (config, revision) = access(root, PROJECT_CONFIG, None).expect("read");
        let mut config = config.expect("config");
        config
            .scripts
            .get_mut("zeta")
            .expect("zeta")
            .insert("command".to_string(), Value::from("edited"));
        access(root, PROJECT_CONFIG, Some((config, revision))).expect("write");
        let text = fs::read_to_string(&path).expect("settings");
        assert!(
            text.contains("# keep this")
                && text.contains("name = 'kept' # private")
                && text.contains("# user settings"),
            "{text}"
        );
        assert!(
            text.find("zeta") < text.find("alpha")
                && text.find("alpha") < text.find("scripts.last"),
            "{text}"
        );
        assert!(text.contains("edited"));
    }
}
