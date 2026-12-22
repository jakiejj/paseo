//! What a gated Cargo command will build and what it compiled.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

/// A Cargo build command, resolved with `cargo metadata --no-deps`.
pub struct Invocation {
    pub subcommand: String,
    /// The Cargo workspace root.
    pub workspace: PathBuf,
    /// Where this command writes, `--target-dir` and `CARGO_TARGET_DIR` included.
    pub target: PathBuf,
    /// Folder of each workspace member by package name.
    pub members: BTreeMap<String, PathBuf>,
}

#[derive(Debug, PartialEq)]
pub struct Units {
    pub workspace: u64,
    pub third_party: u64,
}

#[derive(serde::Deserialize)]
struct Metadata {
    workspace_root: PathBuf,
    target_directory: PathBuf,
    packages: Vec<Package>,
}

#[derive(serde::Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
}

fn metadata_command(cmd: &Command) -> Option<(Command, String, Option<PathBuf>)> {
    if Path::new(cmd.get_program()).file_name()? != "cargo" {
        return None;
    }
    let mut metadata = Command::new(cmd.get_program());
    let cwd = std::env::current_dir()
        .ok()?
        .join(cmd.get_current_dir().unwrap_or(Path::new("")));
    metadata.current_dir(&cwd);
    for (key, value) in cmd.get_envs() {
        if let Some(value) = value {
            metadata.env(key, value);
        } else {
            metadata.env_remove(key);
        }
    }
    let mut args = cmd.get_args().take_while(|a| *a != "--").peekable();
    if args.peek()?.as_encoded_bytes().starts_with(b"+") {
        metadata.arg(args.next()?);
    }
    metadata.args(["metadata", "--no-deps", "--format-version", "1"]);
    let mut target = None;
    let mut subcommand = None;
    while let Some(arg) = args.next() {
        let word = arg.to_str()?;
        let mut parts = word.splitn(2, '=');
        let flag = parts.next()?;
        let inline = parts.next();
        match flag {
            "--config" | "--manifest-path" | "--target-dir" => {
                let value = inline.map(std::ffi::OsStr::new).or_else(|| args.next())?;
                if value.is_empty() {
                    return None;
                }
                if flag == "--target-dir" {
                    target = Some(cwd.join(value));
                } else {
                    metadata.arg(flag).arg(value);
                }
            }
            "--color" | "-Z" | "-C" | "--dir" | "--lockfile-path"
                if inline.is_none() && subcommand.is_none() =>
            {
                args.next()?;
            }
            _ if subcommand.is_some() || word.starts_with('-') => {}
            "b" | "build" | "c" | "check" | "t" | "test" | "clippy" | "bench" | "rustc" | "doc"
            | "d" | "nextest"
                if inline.is_none() =>
            {
                subcommand = Some(word.to_owned())
            }
            _ => return None,
        }
    }
    Some((metadata, subcommand?, target))
}

/// `None` when `cmd` is not a Cargo build or its workspace cannot be read.
pub fn inspect(cmd: &Command) -> Option<Invocation> {
    let (mut metadata, subcommand, target) = metadata_command(cmd)?;
    // --no-deps restricts packages to the workspace members.
    let data: Metadata = serde_json::from_str(&crate::output(&mut metadata).ok()?).ok()?;
    Some(Invocation {
        subcommand,
        workspace: data.workspace_root,
        target: target.unwrap_or(data.target_directory),
        members: data
            .packages
            .into_iter()
            .filter_map(|p| Some((p.name, p.manifest_path.parent()?.to_owned())))
            .collect(),
    })
}

fn dirs(root: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
}

/// Units compiled since `since`. `None` when Cargo's internal layout is not the expected one.
pub fn units(
    target: &Path,
    members: &BTreeMap<String, PathBuf>,
    since: SystemTime,
) -> Option<Units> {
    let mut counts = Units {
        workspace: 0,
        third_party: 0,
    };
    let mut readable = false;
    let profiles = dirs(target).flat_map(|dir| {
        let nested = dirs(&dir).filter(|p| {
            !matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("incremental" | "out" | "build")
            )
        });
        std::iter::once(dir).chain(nested)
    });
    for profile in profiles {
        for package in dirs(&profile.join("build")) {
            let local = package
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| members.contains_key(n));
            let count = if local {
                &mut counts.workspace
            } else {
                &mut counts.third_party
            };
            for unit in dirs(&package) {
                let hash = unit.file_name()?.as_encoded_bytes();
                if hash.len() != 16 || !hash.iter().all(u8::is_ascii_hexdigit) {
                    continue;
                }
                let latest = ["fingerprint/invoked.timestamp", "run/invoked.timestamp"]
                    .into_iter()
                    .filter_map(|stamp| unit.join(stamp).metadata().ok()?.modified().ok())
                    .max();
                if let Some(time) = latest {
                    readable = true;
                    *count += u64::from(time > since);
                }
            }
        }
    }
    readable.then_some(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use std::fs;

    fn fixture() -> Result<(tempfile::TempDir, Command)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['one','two']\nresolver='2'",
        )?;
        for name in ["one", "two"] {
            let dir = root.join(name);
            fs::create_dir_all(dir.join("src"))?;
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'"),
            )?;
            fs::write(dir.join("src/lib.rs"), "")?;
        }
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(&root)
            .env("CARGO_TARGET_DIR", root.join("cache"));
        Ok((tmp, cmd))
    }

    #[test]
    fn resolves_workspace_and_overrides() -> Result<()> {
        let (tmp, mut cmd) = fixture()?;
        let root = tmp.path().canonicalize()?;
        cmd.current_dir(root.join("one"))
            .args(["--color", "never", "check"]);
        let info = inspect(&cmd).context("member")?;
        assert_eq!(info.workspace, root);
        assert_eq!(
            info.members,
            BTreeMap::from([
                ("one".into(), root.join("one")),
                ("two".into(), root.join("two")),
            ])
        );
        assert_eq!(info.target, root.join("cache"));
        cmd.args(["--target-dir", "local", "--", "--target-dir=ignored"]);
        assert_eq!(
            inspect(&cmd).context("override")?.target,
            root.join("one/local")
        );
        let mut outside = Command::new(env!("CARGO"));
        outside
            .env("CARGO_TARGET_DIR", root.join("cache"))
            .args(["b", "--manifest-path"])
            .arg(root.join("Cargo.toml"))
            .arg("--target-dir=other");
        assert_eq!(inspect(&outside).context("outside")?.workspace, root);
        assert_eq!(
            inspect(&outside).context("manifest")?.target,
            std::env::current_dir()?.join("other")
        );
        Ok(())
    }

    #[test]
    fn filters_commands_and_forwards_toolchain() -> Result<()> {
        for word in ["install", "clean", "metadata", "--"] {
            assert!(inspect(Command::new("cargo").args([word, "build"])).is_none());
        }
        assert!(inspect(Command::new("other").arg("build")).is_none());
        let (cmd, sub, _) = metadata_command(Command::new("cargo").args([
            "+x",
            "--config=foo.bar=true",
            "-Z",
            "unstable-options",
            "t",
            "--manifest-path=a",
        ]))
        .context("parse")?;
        assert_eq!(sub, "t");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "+x",
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--config",
                "foo.bar=true",
                "--manifest-path",
                "a"
            ]
        );
        Ok(())
    }

    #[test]
    fn counts_cross_target_script_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let unit = tmp.path().join("triple/custom/build/dep/0123456789abcdef");
        let members = BTreeMap::new();
        let read = |since| units(tmp.path(), &members, since);
        fs::create_dir_all(unit.join("run"))?;
        assert_eq!(read(SystemTime::UNIX_EPOCH), None);
        let stamp = unit.join("run/invoked.timestamp");
        fs::write(&stamp, "")?;
        assert_eq!(
            read(stamp.metadata()?.modified()?),
            Some(Units {
                workspace: 0,
                third_party: 0
            })
        );
        let expected = Units {
            workspace: 0,
            third_party: 1,
        };
        assert_eq!(read(SystemTime::UNIX_EPOCH).as_ref(), Some(&expected));
        fs::create_dir(unit.join("fingerprint"))?;
        fs::write(unit.join("fingerprint/invoked.timestamp"), "")?;
        assert_eq!(read(SystemTime::UNIX_EPOCH), Some(expected));
        Ok(())
    }

    #[test]
    fn tracks_rebuilds() -> Result<()> {
        let (tmp, mut cmd) = fixture()?;
        cmd.arg("build");
        let info = inspect(&cmd).context("build")?;
        for expected in [2, 0, 1] {
            if expected == 1 {
                fs::write(tmp.path().join("one/src/lib.rs"), "pub fn changed() {}")?;
            }
            let since = SystemTime::now();
            crate::output(&mut cmd)?;
            assert_eq!(
                units(&info.target, &info.members, since),
                Some(Units {
                    workspace: expected,
                    third_party: 0
                })
            );
        }
        Ok(())
    }
}
