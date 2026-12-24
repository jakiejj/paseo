use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;

use paseo_protocol::types::{CacheStatus, PopulateMethod, WorkspaceCache};

use super::*;
use crate::populate::Cloner;

fn write(p: &Path, s: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap();
}

fn layer(src: &str) -> CachesFile {
    toml::from_str(src).unwrap()
}

/// A copy-on-write stand-in: a plain copy, which is what a clonefile would
/// produce here. A file named `poison` fails, to exercise the failure path.
fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    if src.file_name() == Some(OsStr::new("poison")) {
        return Err(io::Error::other("poisoned"));
    }
    fs::copy(src, dst).map(|_| ())
}

fn cow() -> Option<Cloner> {
    Some(Cloner {
        method: PopulateMethod::Ficlone,
        file: copy_file,
        tree: None,
        snapshot: None,
    })
}

/// Rules as the built-in layer alone, or with one extra layer merged on top.
fn merged(extra: Option<(Layer, CachesFile)>) -> Effective {
    let mut layers = vec![(Layer::Builtin, builtin())];
    layers.extend(extra);
    merge(&layers)
}

fn only(rules: &[Rule], name: &str) -> Vec<Rule> {
    rules.iter().filter(|r| r.name == name).cloned().collect()
}

fn run_one(
    donor: &Path,
    dest: &Path,
    rules: &[Rule],
    platform: Option<Cloner>,
) -> Vec<WorkspaceCache> {
    run(donor, dest, rules, Duration::from_secs(60), platform, false)
}

fn dirs() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let donor = root.path().join("main");
    let dest = root.path().join("ws");
    fs::create_dir_all(&donor).unwrap();
    fs::create_dir_all(&dest).unwrap();
    (root, donor, dest)
}

#[test]
fn builtin_layer_parses_and_validates() {
    let eff = merged(None);
    let names: Vec<_> = eff.rules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "cargo",
            "npm",
            "bun",
            "pnpm",
            "cocoapods",
            "gradle-cache",
            "gradle-build"
        ]
    );
    assert!(eff.enabled);
    assert_eq!(eff.budget_ms, DEFAULT_BUDGET_MS);
    assert!(
        eff.rules
            .iter()
            .all(|r| r.source == Layer::Builtin && r.enabled)
    );
}

#[test]
fn later_layers_merge_by_name_and_disable() {
    let user = layer("[[rules]]\nname = \"npm\"\nenabled = false\n");
    let project = layer(
        "[[rules]]\nname = \"cargo\"\npath = \"out\"\n\n[[rules]]\nname = \"bogus\"\npath = \"x\"\n",
    );
    let eff = merge(&[
        (Layer::Builtin, builtin()),
        (Layer::User, user),
        (Layer::Project, project),
    ]);
    let npm = eff.rules.iter().find(|r| r.name == "npm").unwrap();
    assert!(!npm.enabled);
    assert_eq!(npm.source, Layer::User);
    assert_eq!(
        npm.keys,
        ["package-lock.json"],
        "unset fields keep the earlier value"
    );
    let cargo = eff.rules.iter().find(|r| r.name == "cargo").unwrap();
    assert_eq!(cargo.path, "out");
    assert_eq!(cargo.when, ["Cargo.lock"]);
    assert_eq!(cargo.busy.as_deref(), Some("target/debug/.cargo-lock"));
    assert_eq!(cargo.source, Layer::Project);
    assert!(
        eff.rules.iter().all(|r| r.name != "bogus"),
        "a new rule without `when` is dropped"
    );
}

#[test]
fn top_level_disable_and_budget() {
    let eff = merged(Some((
        Layer::User,
        layer("enabled = false\nbudget_ms = 250\n"),
    )));
    assert!(!eff.enabled);
    assert_eq!(eff.budget_ms, 250);
}

#[test]
fn rules_reject_paths_outside_the_workspace() {
    let project = layer("[[rules]]\nname = \"up\"\nwhen = \"Cargo.lock\"\npath = \"../x\"\n");
    assert!(
        merged(Some((Layer::Project, project)))
            .rules
            .iter()
            .all(|r| r.name != "up")
    );
}

#[test]
fn optional_keys_are_validated_and_require_at_least_one_match() {
    let project = layer(
        r#"
        [[rules]]
        name = "npm"
        keys = ["..?/"]
        [[rules]]
        name = "cargo"
        keys = ["optional?"]
    "#,
    );
    let rules = merged(Some((Layer::Project, project))).rules;
    assert!(only(&rules, "npm").is_empty());

    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/deps"), "donor");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].reason.as_deref(), Some("no matching key files"));
    assert!(!dest.join("target").exists());
}

#[test]
fn key_mismatch_skips_then_clones() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("package-lock.json"), "A");
    write(&donor.join("node_modules/pkg/index.js"), "x");
    let rules = only(&merged(None).rules, "npm");

    write(&dest.join("package-lock.json"), "B");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].status, CacheStatus::Skipped);
    assert_eq!(
        out[0].reason.as_deref(),
        Some("keys differ: package-lock.json")
    );
    assert!(!dest.join("node_modules").exists());

    write(&dest.join("package-lock.json"), "A");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].status, CacheStatus::Cloned);
    assert_eq!(out[0].reason, None);
    assert_eq!(
        fs::read_to_string(dest.join("node_modules/pkg/index.js")).unwrap(),
        "x"
    );
}

#[test]
fn dependency_caches_require_the_same_lockfile_at_each_root() {
    for (name, lock) in [
        ("bun", "bun.lock"),
        ("bun", "bun.lockb"),
        ("pnpm", "pnpm-lock.yaml"),
    ] {
        let (_root, donor, dest) = dirs();
        let key = Path::new("packages/tool").join(lock);
        let modules = Path::new("packages/tool/node_modules/pkg/index.js");
        fs::create_dir_all(donor.join("packages/tool")).unwrap();
        fs::write(donor.join(&key), b"\0\xff").unwrap();
        write(&donor.join(modules), "from donor");
        let rules = only(&merged(None).rules, name);

        for contents in [None, Some("different")] {
            if let Some(contents) = contents {
                write(&dest.join(&key), contents);
            }
            let out = run_one(&donor, &dest, &rules, cow());
            assert_eq!(out[0].reason, Some(format!("keys differ: {lock}")));
            assert!(!dest.join(modules).exists());
        }

        fs::write(dest.join(&key), b"\0\xff").unwrap();
        let out = run_one(&donor, &dest, &rules, cow());
        assert_eq!(out[0].status, CacheStatus::Cloned);
        assert_eq!(
            fs::read_to_string(dest.join(modules)).unwrap(),
            "from donor"
        );
    }
}

#[test]
fn bun_checks_both_formats_even_when_one_matches() {
    let (_root, donor, dest) = dirs();
    let rules = only(&merged(None).rules, "bun");
    write(&donor.join("node_modules/pkg"), "donor");
    for root in [&donor, &dest] {
        write(&root.join("bun.lockb"), "same");
    }
    write(&dest.join("bun.lock"), "new format");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].reason.as_deref(), Some("keys differ: bun.lock"));
    write(&donor.join("bun.lock"), "other");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].reason.as_deref(), Some("keys differ: bun.lock"));
    assert!(!dest.join("node_modules").exists());
}

#[test]
fn stale_populated_cache_is_reported_and_left_untouched() {
    let (_root, donor, dest) = dirs();
    let rules = only(&merged(None).rules, "pnpm");
    write(&donor.join("pnpm-lock.yaml"), "old");
    write(&dest.join("pnpm-lock.yaml"), "new");
    write(&donor.join("node_modules/pkg"), "donor");
    write(&dest.join("node_modules/pkg"), "populated");
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(
        out[0].reason.as_deref(),
        Some("already present, keys differ: pnpm-lock.yaml")
    );
    assert_eq!(
        fs::read_to_string(dest.join("node_modules/pkg")).unwrap(),
        "populated"
    );
}

#[test]
fn busy_marker_held_by_another_process_skips() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/debug/deps/a.rlib"), "r");
    let marker = donor.join("target/debug/.cargo-lock");
    write(&marker, "");
    let rules = only(&merged(None).rules, "cargo");

    let holder = File::open(&marker).unwrap();
    holder.try_lock().unwrap();
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].status, CacheStatus::Skipped);
    assert_eq!(out[0].reason.as_deref(), Some("busy"));

    holder.unlock().unwrap();
    drop(holder);
    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(
        out[0].status,
        CacheStatus::Cloned,
        "an unlocked marker does not block"
    );
    assert!(dest.join("target/debug/deps/a.rlib").exists());
}

#[test]
fn nested_trigger_clones_beside_its_lock_file() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("packages/app/ios/Podfile.lock"), "pods");
    write(&donor.join("packages/app/ios/Pods/Foo/f.m"), "m");
    write(&dest.join("packages/app/ios/Podfile.lock"), "pods");
    let rules = only(&merged(None).rules, "cocoapods");

    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].path, "packages/app/ios/Pods");
    assert_eq!(out[0].status, CacheStatus::Cloned);
    assert!(dest.join("packages/app/ios/Pods/Foo/f.m").exists());
}

#[test]
fn no_copy_on_write_skips_and_copies_nothing() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/x"), "x");
    let rules = only(&merged(None).rules, "cargo");

    let out = run_one(&donor, &dest, &rules, None);
    assert_eq!(out[0].status, CacheStatus::Skipped);
    assert_eq!(out[0].reason.as_deref(), Some("no copy-on-write"));
    assert!(!dest.join("target").exists());
}

#[test]
fn existing_cache_is_left_alone() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/x"), "from main");
    write(&dest.join("target/x"), "from populate");
    let rules = only(&merged(None).rules, "cargo");

    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].reason.as_deref(), Some("already present"));
    assert_eq!(
        fs::read_to_string(dest.join("target/x")).unwrap(),
        "from populate"
    );
}

#[test]
fn caches_are_not_searched_for_triggers() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("node_modules/pkg/package-lock.json"), "A");
    write(&donor.join("node_modules/pkg/node_modules/x"), "x");
    let rules = only(&merged(None).rules, "npm");

    assert!(run_one(&donor, &dest, &rules, cow()).is_empty());
}

#[test]
fn clone_failure_removes_partial_and_reports() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/ok"), "ok");
    write(&donor.join("target/poison"), "p");
    let rules = only(&merged(None).rules, "cargo");

    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out[0].status, CacheStatus::Skipped);
    assert!(
        out[0]
            .reason
            .as_deref()
            .unwrap()
            .starts_with("clone failed")
    );
    assert!(
        !dest.join("target").exists(),
        "a failed clone leaves nothing behind"
    );
}

#[test]
fn spent_budget_skips_the_rest() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/x"), "x");
    let rules = only(&merged(None).rules, "cargo");

    let out = run(&donor, &dest, &rules, Duration::ZERO, cow(), false);
    assert_eq!(out[0].reason.as_deref(), Some("time budget"));
    assert!(!dest.join("target").exists());
}

#[test]
fn a_clone_reports_its_path_and_rule() {
    let (_root, donor, dest) = dirs();
    write(&donor.join("Cargo.lock"), "lock");
    write(&donor.join("target/x"), "x");
    let rules = only(&merged(None).rules, "cargo");

    let out = run_one(&donor, &dest, &rules, cow());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].rule, "cargo");
    assert_eq!(out[0].path, "target");
    assert_eq!(out[0].status, CacheStatus::Cloned);
    assert_eq!(out[0].reason, None);
}

#[test]
fn project_layer_reads_workspace_caches_from_paseo_json() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    assert_eq!(
        project_layer(p),
        CachesFile::default(),
        "no paseo.json is no layer"
    );
    fs::write(p.join("paseo.json"), r#"{"worktree":{"setup":["x"]}}"#).unwrap();
    assert_eq!(
        project_layer(p),
        CachesFile::default(),
        "no key is no layer"
    );
    fs::write(
        p.join("paseo.json"),
        r#"{"workspaceCaches":{"budgetMs":900,"rules":[{"name":"npm","enabled":false}]}}"#,
    )
    .unwrap();
    let layer = project_layer(p);
    assert_eq!(layer.budget_ms, Some(900));
    let eff = merge(&[(Layer::Builtin, builtin()), (Layer::Project, layer)]);
    let npm = eff.rules.iter().find(|r| r.name == "npm").unwrap();
    assert!(!npm.enabled);
    assert_eq!(npm.source, Layer::Project);
    fs::write(
        p.join("paseo.json"),
        "\u{feff}{\"workspaceCaches\":{\"budgetMs\":900}}\n",
    )
    .unwrap();
    assert_eq!(
        project_layer(p).budget_ms,
        Some(900),
        "a UTF-8 byte order mark is skipped"
    );
    fs::write(p.join("paseo.json"), "{ not json").unwrap();
    assert_eq!(
        project_layer(p),
        CachesFile::default(),
        "broken JSON is ignored"
    );
}

#[test]
fn matching_source_lock_does_not_hide_stale_npm_install() {
    let (_root, donor, dest) = dirs();
    let rules = only(&merged(None).rules, "npm");
    let lock = r#"{"packages":{"":{},"node_modules/tool":{"version":"2"},"packages/app/node_modules/lib":{"version":"3"},"node_modules/native":{"optional":true},"node_modules/mac":{"os":["darwin"]}}}"#;
    for dir in [&donor, &dest] {
        write(&dir.join("package-lock.json"), lock);
    }
    let hidden = dest.join("node_modules/.package-lock.json");
    for contents in [
        r#"{"packages":{"node_modules/tool":{"version":"1"}}}"#,
        r#"{"packages":{"node_modules/tool":{"version":"2"}}}"#,
        r#"{"packages":{"node_modules/tool":{"version":"2"},"packages/app/node_modules/lib":{"version":"2"}}}"#,
        "invalid",
    ] {
        write(&hidden, contents);
        let report = run_one(&donor, &dest, &rules, cow());
        assert_eq!(report[0].reason.as_deref(), Some("stale npm install"));
        assert_eq!(
            fs::read_to_string(&hidden).expect("inherited lock"),
            contents
        );
    }
    write(
        &hidden,
        r#"{"packages":{"node_modules/tool":{"version":"2"},"packages/app/node_modules/lib":{"version":"3"}}}"#,
    );
    assert_eq!(
        run_one(&donor, &dest, &rules, cow())[0].reason.as_deref(),
        Some("already present")
    );
}
