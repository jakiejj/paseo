//! Which directory an instance's CLI uses. A port of `internal/home.ts` and of the directory half
//! of `index.ts`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::{InstanceError, InstanceResult, js_trim};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryMode {
    /// Paseo creates the directory and deletes it with the instance.
    Managed,
    /// The user's own folder, which Paseo never creates, changes or deletes.
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDirectory {
    pub mode: DirectoryMode,
    pub path: String,
}

/// A saved directory choice (`DirectoryFieldValueSchema`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryChoice {
    Managed,
    Custom(String),
}

impl DirectoryChoice {
    /// `None` when the value is not a directory choice.
    pub fn parse(value: &Value) -> Option<Self> {
        match value.get("mode")?.as_str()? {
            "managed" => Some(Self::Managed),
            "custom" => {
                let path = js_trim(value.get("path")?.as_str()?);
                (!path.is_empty()).then(|| Self::Custom(path.to_owned()))
            }
            _ => None,
        }
    }
}

/// Where a choice points: the managed path, or the user's folder as an absolute path with `~`
/// expanded.
pub fn resolve_choice(choice: DirectoryChoice, managed: &str) -> ResolvedDirectory {
    match choice {
        DirectoryChoice::Managed => ResolvedDirectory {
            mode: DirectoryMode::Managed,
            path: managed.to_owned(),
        },
        DirectoryChoice::Custom(path) => ResolvedDirectory {
            mode: DirectoryMode::Custom,
            path: absolute(&paseo_core::services::expand_home(Path::new(&path)))
                .to_string_lossy()
                .into_owned(),
        },
    }
}

/// `path.resolve`: absolute under the working directory, with `.` and `..` folded without looking
/// at the disk.
fn absolute(path: &Path) -> PathBuf {
    let joined = std::env::current_dir().unwrap_or_default().join(path);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// The home an instance selects: its directory setting, unless its own `env` names another.
pub struct SelectedHome {
    variable: String,
    configured: Option<String>,
    directory: Option<ResolvedDirectory>,
}

/// `selectInstanceHome`.
pub fn select_home(
    env: &BTreeMap<String, String>,
    variable: &str,
    directory: Option<&ResolvedDirectory>,
) -> SelectedHome {
    SelectedHome {
        variable: variable.to_owned(),
        configured: env.get(variable).cloned(),
        directory: directory.cloned(),
    }
}

impl SelectedHome {
    fn selected(&self) -> Option<ResolvedDirectory> {
        match &self.configured {
            None => self.directory.clone(),
            Some(path) => Some(ResolvedDirectory {
                mode: DirectoryMode::Custom,
                path: path.clone(),
            }),
        }
    }

    /// The effective path, also when launching is blocked for repair: session discovery needs it.
    pub fn path(&self) -> Option<String> {
        self.selected().map(|d| d.path)
    }

    /// The home a launch is isolated in, or `None` without a directory selection: the CLI then
    /// inherits the user's environment unchanged.
    pub fn for_launch(&self, id: &str) -> InstanceResult<Option<ResolvedDirectory>> {
        if self.directory.is_none() {
            return Ok(None);
        }
        if self.configured.as_deref() == Some("") {
            return Err(InstanceError::configuration(format!(
                "Provider \"{id}\" sets an empty {} in env, which would use your main account. Remove it.",
                self.variable
            )));
        }
        Ok(self.selected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn directory_choices_are_trimmed_and_never_blank() {
        let parse = |v: Value| DirectoryChoice::parse(&v);
        assert_eq!(
            parse(json!({"mode": "managed"})),
            Some(DirectoryChoice::Managed)
        );
        assert_eq!(
            parse(json!({"mode": "custom", "path": " /x "})),
            Some(DirectoryChoice::Custom("/x".into()))
        );
        for bad in [
            json!({"mode": "custom", "path": " "}),
            json!({"mode": "custom"}),
            json!({"mode": "else"}),
            json!("managed"),
            json!(null),
        ] {
            assert_eq!(parse(bad.clone()), None, "{bad}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_custom_path_is_made_absolute_without_touching_the_disk() {
        let path = |p: &str| resolve_choice(DirectoryChoice::Custom(p.into()), "/managed").path;
        assert_eq!(path("/a/../b/./c/"), "/b/c");
        assert_eq!(path("/../x"), "/x");
        let home = dirs::home_dir().expect("a home directory");
        assert_eq!(path("~/x"), home.join("x").to_string_lossy());
        assert_eq!(path("~"), home.to_string_lossy());
        let cwd = std::env::current_dir().expect("a working directory");
        assert_eq!(path("rel"), cwd.join("rel").to_string_lossy());
    }
}
