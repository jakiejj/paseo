//! Ported from the directory, secret and removal parts of `provider-instances.test.ts`.

use std::os::unix::fs::{PermissionsExt, symlink};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

struct Home {
    dir: TempDir,
    storage: Arc<InstanceStorage>,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = InstanceStorage::new(dir.path());
        Self { dir, storage }
    }

    fn state(&self, id: &str, base: &str) -> InstanceState {
        self.storage.for_instance(id, base).unwrap()
    }

    /// As after a daemon restart: nothing in memory remembers an owner or a failure.
    fn restart(&mut self) {
        self.storage = InstanceStorage::new(self.dir.path());
    }

    fn managed(&self, id: &str) -> PathBuf {
        self.dir.path().join("providers").join(id)
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("provider-secrets.json")
    }

    fn saved(&self) -> Value {
        std::fs::read(self.file()).map_or(json!({"instances": {}, "owners": {}}), |bytes| {
            serde_json::from_slice(&bytes).unwrap()
        })
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn set(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
        .collect()
}

async fn retire(state: &InstanceState) -> InstanceResult<()> {
    state.retire()?.run(|_| async { Ok(()) }).await
}

/// Makes deleting `dir` fail until the returned folder is writable again.
fn lock_directory(dir: &Path) -> PathBuf {
    let held = dir.join("held");
    std::fs::create_dir(&held).unwrap();
    std::fs::write(held.join("login"), "stale-login").unwrap();
    chmod(&held, 0o500);
    held
}

#[tokio::test]
async fn a_failed_ownership_write_leaves_the_directory_available_to_retry() {
    let home = Home::new();
    let state = home.state("work", "claude");
    state.read_secrets().await.unwrap();
    std::fs::create_dir(home.dir.path().join("providers")).unwrap();
    chmod(home.dir.path(), 0o500);
    let failed = state.ensure_directory().await;
    chmod(home.dir.path(), 0o700);
    failed.unwrap_err();
    assert!(!home.managed("work").exists());
    assert_eq!(state.ensure_directory().await, Ok(home.managed("work")));
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_first_launches_share_the_directory_one_of_them_creates() {
    let home = Home::new();
    let state = Arc::new(home.state("work", "claude"));
    let launches = (0..8).map(|_| {
        let state = state.clone();
        tokio::spawn(async move { state.ensure_directory().await })
    });
    for launch in futures::future::join_all(launches).await {
        assert_eq!(launch.unwrap(), Ok(home.managed("work")));
    }
    retire(&state).await.unwrap();
    assert!(!home.managed("work").exists());
}

#[tokio::test]
async fn overlapping_launches_never_adopt_a_folder_the_user_already_had_there() {
    let home = Home::new();
    std::fs::create_dir_all(home.managed("work")).unwrap();
    let state = home.state("work", "claude");
    let (first, second) = tokio::join!(state.ensure_directory(), state.ensure_directory());
    first.unwrap_err();
    second.unwrap_err();
    retire(&state).await.unwrap();
    assert!(home.managed("work").exists());
}

#[tokio::test]
async fn takeover_respects_persisted_directory_ownership() {
    for (metadata, removed) in [
        (
            json!({"owners": {"work": "claude"}, "managedDirectories": ["work"]}),
            true,
        ),
        (
            json!({"owners": {}, "pendingDeletion": ["work"], "managedDirectories": ["work"]}),
            true,
        ),
        (
            json!({"owners": {"work": "claude"}, "managedDirectories": []}),
            false,
        ),
    ] {
        let home = Home::new();
        std::fs::create_dir_all(home.managed("work")).unwrap();
        let mut file = metadata.clone();
        file["version"] = json!(1);
        file["instances"] = json!({});
        std::fs::write(home.file(), file.to_string()).unwrap();
        home.state("work", "codex").read_secrets().await.unwrap();
        assert_eq!(home.managed("work").exists(), !removed, "{metadata}");
    }
}

#[tokio::test]
async fn managed_fields_refuse_a_linked_home() {
    let home = Home::new();
    let target = home.dir.path().join("target");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(home.dir.path().join("providers")).unwrap();
    symlink(&target, home.managed("work")).unwrap();
    let state = home.state("work", "claude");
    state.ensure_directory().await.unwrap_err();

    // Nor one swapped in after Paseo created its own.
    std::fs::remove_file(home.managed("work")).unwrap();
    state.ensure_directory().await.unwrap();
    std::fs::remove_dir(home.managed("work")).unwrap();
    symlink(&target, home.managed("work")).unwrap();
    state.ensure_directory().await.unwrap_err();
}

#[tokio::test]
async fn allocates_a_private_directory_under_the_daemon_home() {
    let home = Home::new();
    let state = home.state("claude-work", "claude");
    let dir = state.ensure_directory().await.unwrap();
    assert_eq!(dir, home.managed("claude-work"));
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(state.ensure_directory().await, Ok(dir));
}

#[test]
fn rejects_a_bad_id_before_touching_anything() {
    let home = Home::new();
    for id in [
        "../escape",
        "a/b",
        "a\\b",
        "..",
        ".hidden",
        "Upper",
        "",
        "-lead",
        "x/../../y",
    ] {
        let error = home.storage.for_instance(id, "claude").err().unwrap();
        assert!(error.to_string().contains("Provider ID"), "{id}: {error}");
    }
    assert!(!home.file().exists());
}

#[tokio::test]
async fn retiring_removes_the_directory_and_everything_in_it_and_again_is_not_an_error() {
    let home = Home::new();
    let outside = home.dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "").unwrap();
    let state = home.state("work", "claude");
    let dir = state.ensure_directory().await.unwrap();
    std::fs::write(dir.join("login.json"), "{}").unwrap();
    symlink(&outside, dir.join("skills")).unwrap();
    retire(&state).await.unwrap();
    assert!(!dir.exists());
    assert!(outside.join("kept").exists());
    retire(&home.state("work", "claude")).await.unwrap();
}

#[tokio::test]
async fn stores_secrets_in_a_private_versioned_file() {
    let home = Home::new();
    let state = home.state("zai", "claude");
    state
        .set_secrets(&set(&[("apiKey", Some("sk-1"))]))
        .await
        .unwrap();
    assert_eq!(
        home.saved(),
        json!({
            "version": 1,
            "instances": {"zai": {"apiKey": "sk-1"}},
            "owners": {"zai": "claude"},
            "managedDirectories": [],
        })
    );
    assert_eq!(mode(&home.file()), 0o600);
    let other = home.state("other", "claude");
    assert!(other.read_secrets().await.unwrap().is_empty());

    // Left-out keys stay, `None` clears, and an instance without keys leaves no entry.
    state
        .set_secrets(&set(&[("token", Some("t")), ("empty", Some(""))]))
        .await
        .unwrap();
    state.set_secrets(&set(&[("apiKey", None)])).await.unwrap();
    assert_eq!(home.saved()["instances"]["zai"]["token"], "t");
    let keys = ["apiKey", "token", "empty"].map(String::from);
    let status = state.secret_status(&keys).await.unwrap();
    assert_eq!(
        status.values().copied().collect::<Vec<_>>(),
        [false, false, true],
        "in key order: apiKey, empty, token"
    );
    state
        .set_secrets(&set(&[("token", None), ("empty", None)]))
        .await
        .unwrap();
    assert_eq!(home.saved()["instances"], json!({}));
}

#[tokio::test]
async fn retiring_an_instance_drops_only_its_entry() {
    let home = Home::new();
    let a = home.state("a", "claude");
    a.set_secrets(&set(&[("k", Some("1"))])).await.unwrap();
    let b = home.state("b", "claude");
    b.set_secrets(&set(&[("k", Some("2"))])).await.unwrap();
    retire(&a).await.unwrap();
    assert_eq!(home.saved()["instances"], json!({"b": {"k": "2"}}));
}

#[tokio::test]
async fn a_newer_state_replaces_the_earlier_one() {
    let home = Home::new();
    let claude = home.state("work", "claude");
    claude
        .set_secrets(&set(&[("apiKey", Some("claude-key"))]))
        .await
        .unwrap();
    let same = home.state("work", "claude");
    assert_eq!(same.read_secrets().await.unwrap()["apiKey"], "claude-key");
    let codex = home.state("work", "codex");
    codex
        .set_secrets(&set(&[("apiKey", Some("codex-key"))]))
        .await
        .unwrap();
    for old in [&claude, &same] {
        assert!(old.is_retired());
        let error = old.read_secrets().await.unwrap_err();
        assert_eq!(
            error,
            InstanceError::Configuration("Provider \"work\" was removed.".into())
        );
        old.set_secrets(&set(&[("apiKey", Some("late"))]))
            .await
            .unwrap_err();
        let error = retire(old).await.unwrap_err();
        assert!(error.to_string().contains("replaced"));
    }
    assert_eq!(
        home.saved()["instances"],
        json!({"work": {"apiKey": "codex-key"}})
    );
}

#[tokio::test]
async fn an_unreadable_file_is_kept_and_reported_without_its_content() {
    let home = Home::new();
    let broken = r#"{"version":1,"instances":{"a":{"apiKey":"sk-leaky"}} not json"#;
    std::fs::write(home.file(), broken).unwrap();
    let state = home.state("a", "claude");
    let error = state.read_secrets().await.unwrap_err().to_string();
    assert!(error.contains("not valid"), "{error}");
    assert!(!error.contains("sk-leaky") && !error.contains("not json"));
    let error = state
        .set_secrets(&set(&[("apiKey", Some("sk-1"))]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("provider-secrets"));
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), broken);
}

#[tokio::test]
async fn a_locked_directory_loses_its_keys_and_is_removed_by_the_next_claim() {
    // By the same process, and after a restart.
    for restart in [false, true] {
        let mut home = Home::new();
        let removed = home.state("work", "claude");
        removed
            .set_secrets(&set(&[("apiKey", Some("old"))]))
            .await
            .unwrap();
        let dir = removed.ensure_directory().await.unwrap();
        let held = lock_directory(&dir);
        retire(&removed).await.unwrap_err();
        assert_eq!(home.saved()["instances"], json!({}));
        if restart {
            home.restart();
        }
        let replacement = home.state("work", "claude");
        let error = replacement.read_secrets().await.unwrap_err();
        assert!(
            matches!(&error, InstanceError::Configuration(m) if m.contains("removing the previous instance"))
        );
        chmod(&held, 0o700);
        assert!(replacement.read_secrets().await.unwrap().is_empty());
        assert!(!dir.exists());
    }
}

#[tokio::test]
async fn keys_that_could_not_be_deleted_are_deleted_before_a_replacement_reads_them() {
    let home = Home::new();
    let removed = home.state("work", "claude");
    removed
        .set_secrets(&set(&[("apiKey", Some("old"))]))
        .await
        .unwrap();
    chmod(home.dir.path(), 0o500);
    let result = retire(&removed).await;
    chmod(home.dir.path(), 0o700);
    result.unwrap_err();
    let replacement = home.state("work", "claude");
    assert!(replacement.read_secrets().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_claim_waits_for_the_work_of_the_state_it_replaces() {
    let home = Home::new();
    let old = home.state("work", "claude");
    old.ensure_directory().await.unwrap();
    let work = old.track();
    let new = home.state("work", "codex");
    let mut reading = std::pin::pin!(new.read_secrets());
    assert!((&mut reading).now_or_never().is_none());
    assert_eq!(home.saved()["owners"]["work"], "claude");
    drop(work);
    reading.await.unwrap();
    assert_eq!(home.saved()["owners"]["work"], "codex");
}

#[tokio::test]
async fn a_retired_state_still_waiting_to_claim_gives_way_to_its_own_removal() {
    let home = Home::new();
    let old = home.state("work", "claude");
    let old_work = old.track();
    let state = Arc::new(home.state("work", "codex"));
    let reading = {
        let (state, work) = (state.clone(), state.track());
        tokio::spawn(async move {
            let _work = work;
            state.read_secrets().await
        })
    };
    tokio::task::yield_now().await;
    let removal = state.retire().unwrap();
    drop(old_work);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        removal.run(|_| async { Ok(()) }).await.unwrap();
        reading.await.unwrap().unwrap_err();
    })
    .await
    .expect("the removal and the claim do not wait for each other");
}
