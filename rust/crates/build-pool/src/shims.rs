//! Host tools inherited by RS provider processes. These are cooperative PATH
//! shims, not a sandbox. Keep interactive tools on their original stdio.
use super::{Args, Pool, inherited, run_job};
use anyhow::{Context, Result};
use clap::Parser;
use std::{
    env, fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

const TOOLS: &[&str] = &[
    "cargo",
    "npm",
    "npx",
    "pnpm",
    "bun",
    "yarn",
    "turbo",
    "xcodebuild",
    "tsc",
    "tsgo",
    "vitest",
];

fn heavy(tool: &str, args: &[&str]) -> bool {
    if (matches!(tool, "tsc" | "tsgo" | "vitest" | "bun") && args.contains(&"-w"))
        || args.iter().any(|s| {
            matches!(
                *s,
                "-h" | "--help"
                    | "-V"
                    | "--version"
                    | "--watch"
                    | "--watchAll"
                    | "--interactive"
                    | "-list"
                    | "-showBuildSettings"
            ) || s.starts_with("--watch=")
        })
    {
        return false;
    }
    let mut words = args.iter().copied();
    let mut next = || loop {
        let Some(arg) = words.next() else { break "" };
        match arg {
            "-w" if tool == "pnpm" => {}
            "--workspace" | "-w" | "--prefix" | "-C" | "--dir" | "--filter" | "--cwd"
            | "--manifest-path" | "--config" => {
                words.next();
            }
            arg if arg.starts_with('-') || (tool == "cargo" && arg.starts_with('+')) => {}
            _ => break arg,
        }
    };
    let first = next();
    let script = |s: &str| {
        !s.split(':').any(|word| word == "watch")
            && matches!(
                s.split(':').next(),
                Some(
                    "build"
                        | "test"
                        | "typecheck"
                        | "check"
                        | "lint"
                        | "bundle"
                        | "compile"
                        | "pack"
                )
            )
    };
    match tool {
        "cargo" => matches!(
            first,
            "b" | "build"
                | "c"
                | "check"
                | "test"
                | "t"
                | "clippy"
                | "bench"
                | "install"
                | "doc"
                | "d"
                | "rustc"
                | "nextest"
        ),
        "npm" | "pnpm" | "bun" | "yarn" => match first {
            "ci" | "install" | "i" | "add" | "rebuild" => true,
            "run" | "run-script" => script(next()),
            "exec" | "x" => matches!(next(), "tsc" | "tsgo" | "turbo" | "vitest"),
            _ => script(first),
        },
        "npx" => {
            matches!(
                first,
                "tsc" | "tsgo" | "turbo" | "vitest" | "webpack" | "rollup"
            ) || matches!(first, "expo" | "vite" | "next") && matches!(next(), "build" | "export")
        }
        "tsc" | "tsgo" | "xcodebuild" => true,
        "vitest" => first == "run",
        "turbo" => script(if first == "run" { next() } else { first }),
        _ => false,
    }
}

fn executable(name: &str, me: &Path) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|d| d.is_absolute())
        .find_map(|dir| {
            let file = dir.join(name);
            let meta = file.metadata().ok()?;
            (meta.is_file()
                && meta.permissions().mode() & 0o111 != 0
                && file.canonicalize().ok()? != me)
                .then_some(file)
        })
}

pub fn install(home: &Path, exe: &Path) -> Result<()> {
    let dir = home.join("build-shims");
    fs::create_dir_all(&dir)?;
    let me = exe.canonicalize()?;
    for name in TOOLS.iter().copied().chain(["paseo-build"]) {
        let path = dir.join(name);
        if name != "paseo-build" && executable(name, &me).is_none() {
            if path.is_symlink() {
                fs::remove_file(path)?;
            }
            continue;
        }
        let tmp = tempfile::tempdir_in(&dir)?;
        let link = tmp.path().join(name);
        std::os::unix::fs::symlink(exe, &link)?;
        fs::rename(link, path)?;
    }
    Ok(())
}

pub fn dispatch() -> Option<Result<i32>> {
    let mut args = env::args_os();
    let path = PathBuf::from(args.next()?);
    let name = path.file_name()?.to_str()?;
    if name != "paseo-build" && !TOOLS.contains(&name) {
        return None;
    }
    let argv: Vec<_> = args.collect();
    Some((|| {
        if name == "paseo-build" {
            let parsed = Args::parse();
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(super::run(&parsed));
        }
        let tool = executable(name, &env::current_exe()?.canonicalize()?)
            .with_context(|| format!("{name} is unavailable on PATH"))?;
        let mut cmd = Command::new(tool);
        cmd.args(&argv);
        let words: Vec<_> = argv.iter().map(|s| s.to_str().unwrap_or("")).collect();
        if !heavy(name, &words)
            || env::var_os("PASEO_BUILD_ACTIVE").is_some()
                && env::var_os("PASEO_BUILD_PERMIT").is_none()
        {
            return Err(cmd.exec().into());
        }
        let pool = Pool::open()?;
        if inherited(&pool)? {
            return Err(cmd.exec().into());
        }
        if let Some(project) = super::local_project(&pool) {
            let bin = pool.root.join("toolchains").join(&project).join("bin");
            // Use the resolved absolute path when only the interpreter is
            // overridden. Searching PATH again would recurse into this shim.
            let program = if bin.join(name).is_file() {
                name
            } else {
                cmd.get_program().to_str().context("invalid tool path")?
            };
            cmd = super::project_command(&pool, &project, program)?;
            cmd.args(&argv);
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            // TEMP(build-metrics): remove after 2027-01-06
            .block_on(super::metrics::scope(async {
                let (project, repo) = super::caller();
                let queued = std::time::Instant::now();
                let leases = pool
                    .acquire(super::Slot::None, true, &project, repo.as_deref())
                    .await?;
                let wait = queued.elapsed();
                run_job(&pool, &project, cmd, &leases, wait, true).await
            })) // TEMP(build-metrics): remove after 2027-01-06
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognizes_builds_and_preserves_interactive_commands() {
        for (tool, args) in [
            ("npm", "ci"),
            ("npm", "--workspace app run build:server"),
            ("bun", "run check"),
            ("cargo", "+stable test"),
            ("pnpm", "--filter cli run build"),
            ("npx", "expo export"),
            ("vitest", "run file"),
            ("xcodebuild", "-scheme App build"),
        ] {
            assert!(
                heavy(tool, &args.split_whitespace().collect::<Vec<_>>()),
                "{tool} {args}"
            );
        }
        for (tool, args) in [
            ("npm", "--version"),
            ("npm", "run dev"),
            ("npm", "run test:watch"),
            ("npm", "run test:unit -- --watch"),
            ("bun", "--version"),
            ("bun", "run server.ts"),
            ("cargo", "metadata"),
            ("vitest", "watch"),
            ("npx", "expo start"),
            ("xcodebuild", "-list"),
        ] {
            assert!(
                !heavy(tool, &args.split_whitespace().collect::<Vec<_>>()),
                "{tool} {args}"
            );
        }
    }
}
