//! file.write / file.upload / file.download / fs.suggest / fs.entry.* / fs.file
//! through a real `Ctx`, and uploads over a real socket.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use paseo_core::client::Client;
use serde_json::{Value, json};

mod common;

use common::{Setup, agent, client};

/// A plain (non-git) project folder `proj` with its main workspace open, and
/// a directory outside it.
struct Env {
    e: common::Env,
    root: PathBuf,
    outside: PathBuf,
    _outside: tempfile::TempDir,
    wid: String,
}

impl std::ops::Deref for Env {
    type Target = common::Env;
    fn deref(&self) -> &common::Env {
        &self.e
    }
}

async fn env() -> anyhow::Result<Env> {
    let e = Setup {
        name: "proj",
        git: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (_, wid) = e.open().await?;
    let outside = tempfile::tempdir()?;
    Ok(Env {
        root: e.repo.clone(),
        outside: std::fs::canonicalize(outside.path())?,
        _outside: outside,
        e,
        wid,
    })
}

#[tokio::test]
async fn cwd_resolves_home_and_respects_path_boundaries() -> anyhow::Result<()> {
    let e = env().await?;
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let dir = tempfile::tempdir_in(home)?;
    let root = dir.path().join("repo");
    std::fs::create_dir(&root)?;
    e.call("project.open", json!({"path":root})).await?;
    let relative = PathBuf::from("~").join(dir.path().file_name().unwrap_or_default());
    e.call(
        "file.write",
        json!({"cwd":relative.join("repo"),"path":"note","text":"ok"}),
    )
    .await?;
    let read = e
        .call(
            "file.read",
            json!({"cwd":"/","path":relative.join("repo/note")}),
        )
        .await?;
    assert_eq!(read["text"], "ok");
    assert_eq!(
        e.code("file.list", json!({"cwd":relative.join("repo-extra")}))
            .await,
        "not_found"
    );
    Ok(())
}

#[tokio::test]
async fn cwd_without_workspace_uses_directory_as_file_root() -> anyhow::Result<()> {
    let e = env().await?;
    let cwd = &e.outside;
    let file = json!({"cwd":cwd,"path":"note.txt"});
    e.call(
        "file.write",
        json!({"cwd":cwd,"path":"note.txt","text":"hello"}),
    )
    .await?;
    assert_eq!(
        e.call("file.list", json!({"cwd":cwd})).await?[0]["path"],
        "note.txt"
    );
    assert_eq!(
        e.call("file.search", json!({"cwd":cwd,"query":"note"}))
            .await?,
        json!(["note.txt"])
    );
    assert_eq!(
        e.call_as(preset_client("operator"), "file.download", file)
            .await?["size"],
        5
    );
    e.call(
        "fs.entry.rename",
        json!({"cwd":cwd,"path":"note.txt","to":"moved.txt"}),
    )
    .await?;
    assert_eq!(std::fs::read_to_string(cwd.join("moved.txt"))?, "hello");
    for caller in [preset_client("viewer"), agent(&e, "agt_a", &e.wid)] {
        assert_eq!(
            e.call_as(caller, "file.list", json!({"cwd":cwd}))
                .await
                .unwrap_err()
                .code,
            "forbidden"
        );
    }
    assert_eq!(
        e.code(
            "file.write",
            json!({"cwd":cwd,"path":"../escape","text":"x"})
        )
        .await,
        "forbidden"
    );
    std::fs::create_dir_all(&e.ctx.config.home)?;
    std::fs::write(e.ctx.config.home.join("private-marker"), "hidden")?;
    let parent = e.ctx.config.home.parent().unwrap();
    assert_eq!(
        e.call(
            "file.search",
            json!({"cwd":parent,"query":"private-marker"})
        )
        .await?,
        json!([])
    );
    let home_name = e.ctx.config.home.file_name().unwrap().to_str().unwrap();
    for (preset, visible) in [("owner", true), ("operator", false)] {
        let listed = e
            .call_as(preset_client(preset), "file.list", json!({"cwd":parent}))
            .await?;
        assert_eq!(names(&listed).contains(&home_name), visible, "{listed}");
    }
    let above = parent.parent().unwrap();
    for method in ["fs.entry.delete", "fs.entry.duplicate"] {
        assert_eq!(
            e.code(
                method,
                json!({"cwd":above,"path":parent.file_name().unwrap().to_str()})
            )
            .await,
            "forbidden"
        );
    }
    std::os::unix::fs::symlink("missing", cwd.join("broken"))?;
    e.call("fs.entry.delete", json!({"cwd":cwd,"path":"broken"}))
        .await?;
    assert!(std::fs::symlink_metadata(cwd.join("broken")).is_err());
    std::os::unix::fs::symlink(&e.ctx.config.home, cwd.join("state"))?;
    assert_eq!(
        e.code("file.list", json!({"cwd":cwd,"path":"state"})).await,
        "forbidden"
    );
    Ok(())
}

#[tokio::test]
async fn cwd_file_targets_use_deepest_active_workspace_and_enforce_scope() -> anyhow::Result<()> {
    let e = env().await?;
    let nested = e.root.join("inner");
    std::fs::create_dir_all(nested.join("sub"))?;
    let opened = e.call("project.open", json!({"path":nested})).await?;
    let sub = nested.join("sub");
    let target = json!({"cwd":sub,"path":"../sub/t.txt","text":"hello"});
    let written = e.call("file.write", target.clone()).await?;
    assert_eq!(written["path"], "sub/t.txt");
    let read = e
        .call("file.read", json!({"cwd":"/","path":sub.join("t.txt")}))
        .await?;
    assert_eq!(read["text"], "hello");
    assert!(read["mtime"].is_i64());
    assert_eq!(read["mtime"], written["mtime"]);
    let chunk = e
        .call("file.download", json!({"cwd":sub,"path":"t.txt"}))
        .await?;
    assert_eq!(chunk["mtime"], written["mtime"]);
    let err = e
        .call_as(agent(&e, "agt_a", &e.wid), "file.write", target.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert_eq!(
        e.code("file.list", json!({"cwd":sub,"workspace_id":e.wid}))
            .await,
        "bad_request"
    );
    assert_eq!(
        e.code("file.read", json!({"cwd":e.root,"path":"../outside"}))
            .await,
        "not_found"
    );
    std::os::unix::fs::symlink(&e.outside, sub.join("link"))?;
    assert_eq!(
        e.code(
            "file.write",
            json!({"cwd":sub,"path":"link/x","text":"bad"})
        )
        .await,
        "forbidden"
    );
    e.call("workspace.archive", json!({"id":opened["workspace"]["id"]}))
        .await?;
    let written = e.call("file.write", target).await?;
    assert_eq!(written["path"], "inner/sub/t.txt");
    Ok(())
}

#[tokio::test]
async fn cwd_entry_names_and_suffix_search() -> anyhow::Result<()> {
    let e = env().await?;
    let create = |name: &str| json!({"cwd":e.root,"path":"src","name":name,"kind":"file"});
    for name in ["..", "a/b", r"a\b", ""] {
        assert_eq!(e.code("fs.entry.create", create(name)).await, "bad_request");
    }
    e.call("fs.entry.create", create("a.txt")).await?;
    let sub = e.root.join("src");
    e.call(
        "fs.entry.rename",
        json!({"cwd":sub,"path":"a.txt","name":"long.txt"}),
    )
    .await?;
    e.call(
        "fs.entry.duplicate",
        json!({"cwd":sub,"path":"long.txt","to":"short.txt"}),
    )
    .await?;
    let items = e
        .call(
            "file.search",
            json!({"cwd":sub,"query":"./long.txt","limit":1,"suffix":true}),
        )
        .await?;
    assert_eq!(items, json!(["long.txt"]));
    // A link can differ in case; the answer has the file's own spelling.
    let query = json!({"cwd":e.root,"query":"SRC/Long.txt","limit":1,"suffix":true});
    let items = e.call("file.search", query).await?;
    assert_eq!(items, json!(["src/long.txt"]));
    let list = e.call("file.list", json!({"cwd":sub})).await?;
    assert_eq!(list[0]["path"], "src/long.txt");
    e.call("fs.entry.delete", json!({"cwd":sub,"path":"short.txt"}))
        .await?;
    assert!(!sub.join("short.txt").exists());
    Ok(())
}

#[tokio::test]
async fn write_creates_replaces_and_stays_inside() -> anyhow::Result<()> {
    let e = env().await?;
    let w = |path: &str, extra: Value| {
        let mut p = json!({"workspace_id": e.wid, "path": path, "text": "hi"});
        if let (Some(p), Some(x)) = (p.as_object_mut(), extra.as_object()) {
            p.extend(x.clone());
        }
        p
    };
    let r = e.call("file.write", w("new/dir/b.txt", json!({}))).await?;
    assert_eq!(r["path"], "new/dir/b.txt");
    assert_eq!(r["size"], 2);
    assert!(r["mtime"].is_i64());
    assert_eq!(std::fs::read_to_string(e.root.join("new/dir/b.txt"))?, "hi");

    // Overwrite by default keeps the mode; overwrite:false refuses.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(e.root.join("a.txt"), std::fs::Permissions::from_mode(0o755))?;
    e.call("file.write", w("a.txt", json!({}))).await?;
    let mode = std::fs::metadata(e.root.join("a.txt"))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        e.code("file.write", w("a.txt", json!({"overwrite": false})))
            .await,
        "conflict"
    );

    // Binary content.
    let bin = [0u8, 1, 2, 255];
    let p = json!({"workspace_id": e.wid, "path": "b.bin", "base64": B64.encode(bin)});
    e.call("file.write", p).await?;
    assert_eq!(std::fs::read(e.root.join("b.bin"))?, bin);

    // Escapes: `..`, absolute paths, a symlinked dir pointing out, `.git`, dirs, the root.
    std::os::unix::fs::symlink(&e.outside, e.root.join("out"))?;
    for (bad, code) in [
        ("../x.txt", "forbidden"),
        ("/etc/x.txt", "forbidden"),
        ("out/x.txt", "forbidden"),
        ("out/deeper/x.txt", "forbidden"),
        (".git/hooks/pre-commit", "forbidden"),
        ("new", "bad_request"),
        (".", "bad_request"),
        ("a.txt/x", "bad_request"),
    ] {
        assert_eq!(e.code("file.write", w(bad, json!({}))).await, code, "{bad}");
    }
    assert!(!e.outside.join("x.txt").exists());
    assert!(!e.outside.join("deeper").exists());

    // Neither or both contents, and over the cap.
    let none = json!({"workspace_id": e.wid, "path": "c.txt"});
    assert_eq!(e.code("file.write", none).await, "bad_request");
    let big = "x".repeat(5 * 1024 * 1024 + 1);
    assert_eq!(
        e.code("file.write", w("c.txt", json!({"text": big}))).await,
        "bad_request"
    );
    // No temp files left behind.
    let leftovers: Vec<_> = std::fs::read_dir(&e.root)?
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().contains(".paseo-"))
        .collect();
    assert!(leftovers.is_empty());
    Ok(())
}

#[tokio::test]
async fn agents_write_only_in_scope() -> anyhow::Result<()> {
    let e = env().await?;
    let agent = |ws: &str| agent(&e, "agt_a", ws);
    let p = json!({"workspace_id": e.wid, "path": "x.txt", "text": "x"});
    e.call_as(agent(&e.wid), "file.write", p.clone()).await?;
    let err = e.call_as(agent("ws_other"), "file.write", p).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    // Upload and download are client-only.
    let p = json!({"workspace_id": e.wid, "path": "x.txt"});
    let err = e.call_as(agent(&e.wid), "file.download", p).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn download_in_chunks() -> anyhow::Result<()> {
    let e = env().await?;
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(e.root.join("d.bin"), &data)?;
    let mut got = vec![];
    let mut offset = 0u64;
    loop {
        let c = e
            .call(
                "file.download",
                json!({"workspace_id": e.wid, "path": "d.bin", "offset": offset, "length": 4096}),
            )
            .await?;
        got.extend(B64.decode(c["base64"].as_str().unwrap_or_default())?);
        assert_eq!(c["size"], 10_000);
        offset = got.len() as u64;
        if c["eof"] == true {
            break;
        }
    }
    assert_eq!(got, data);
    let past = json!({"workspace_id": e.wid, "path": "d.bin", "offset": 10_001});
    assert_eq!(e.code("file.download", past).await, "bad_request");
    let out = json!({"workspace_id": e.wid, "path": "../x"});
    assert_eq!(e.code("file.download", out).await, "forbidden");
    // Empty file: one empty chunk at eof.
    std::fs::write(e.root.join("empty"), "")?;
    let c = e
        .call(
            "file.download",
            json!({"workspace_id": e.wid, "path": "empty"}),
        )
        .await?;
    assert_eq!(c["eof"], true);
    assert_eq!(c["base64"], "");
    Ok(())
}

#[tokio::test]
async fn upload_needs_a_connection() -> anyhow::Result<()> {
    let e = env().await?;
    let p = json!({"workspace_id": e.wid, "path": "u.bin", "size": 3});
    assert_eq!(e.code("file.upload", p).await, "bad_request");
    Ok(())
}

#[tokio::test]
async fn upload_over_a_socket() -> anyhow::Result<()> {
    let e = env().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(e.ctx.clone(), listener));
    let (_, token) = e.ctx.auth.issue_client("phone").await?;
    let c = Client::connect(&url, &token).await?;

    let start = |path: &str, size: u64, overwrite: bool| json!({"workspace_id": e.wid, "path": path, "size": size, "overwrite": overwrite});
    let channel = |r: &Value| r["channel"].as_u64().unwrap_or_default() as u16;
    let finish = |r: &Value| json!({"upload": r["upload"]});

    // Exact size, in two frames, into a new directory.
    let r = c
        .call("file.upload", start("up/u.bin", 6, false), None)
        .await?;
    c.upload(channel(&r), b"abc".to_vec().into(), false).await?;
    c.upload(channel(&r), b"def".to_vec().into(), true).await?;
    let done = c.call("file.upload.finish", finish(&r), None).await?;
    assert_eq!(done["path"], "up/u.bin");
    assert_eq!(done["size"], 6);
    assert!(done["mtime"].is_i64());
    let second = c
        .call(
            "file.upload",
            json!({"cwd":e.root.join("up"),"path":"v.bin","size":3}),
            None,
        )
        .await?;
    c.upload(channel(&second), b"abc".to_vec().into(), true)
        .await?;
    let uploaded = c.call("file.upload.finish", finish(&second), None).await?;
    assert_eq!(uploaded["path"], "up/v.bin");
    assert!(uploaded["mtime"].is_i64());
    std::fs::remove_file(e.root.join("up/v.bin"))?;
    assert_eq!(std::fs::read(e.root.join("up/u.bin"))?, b"abcdef");

    // Existing file without overwrite: refused up front.
    let err = c
        .call("file.upload", start("up/u.bin", 1, false), None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("conflict"));

    // Short upload fails and leaves the old file alone.
    let r = c
        .call("file.upload", start("up/u.bin", 6, true), None)
        .await?;
    c.upload(channel(&r), b"xy".to_vec().into(), true).await?;
    let err = c.call("file.upload.finish", finish(&r), None).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    assert_eq!(std::fs::read(e.root.join("up/u.bin"))?, b"abcdef");

    // Long upload fails too.
    let r = c
        .call("file.upload", start("long.bin", 2, false), None)
        .await?;
    c.upload(channel(&r), b"xyz".to_vec().into(), true).await?;
    let err = c.call("file.upload.finish", finish(&r), None).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    assert!(!e.root.join("long.bin").exists());

    // Zero bytes, overwrite.
    let r = c
        .call("file.upload", start("up/u.bin", 0, true), None)
        .await?;
    c.upload(channel(&r), Vec::new().into(), true).await?;
    c.call("file.upload.finish", finish(&r), None).await?;
    assert_eq!(std::fs::read(e.root.join("up/u.bin"))?, b"");

    // Over the cap and outside the workspace.
    let huge = start("h.bin", 512 * 1024 * 1024 + 1, false);
    let err = c.call("file.upload", huge, None).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    let err = c
        .call("file.upload", start("../h.bin", 1, false), None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));

    // Unknown upload id.
    let err = c
        .call("file.upload.finish", json!({"upload": "upl_nope"}), None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("not_found"));

    // A dropped connection ends the upload without a file.
    let c2 = Client::connect(&url, &token).await?;
    let r = c2
        .call("file.upload", start("dropped.bin", 10, false), None)
        .await?;
    c2.upload(channel(&r), b"abc".to_vec().into(), false)
        .await?;
    c2.close();
    drop(c2);
    let err = tokio::time::timeout(
        Duration::from_secs(10),
        c.call("file.upload.finish", finish(&r), None),
    )
    .await?
    .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    assert!(!e.root.join("dropped.bin").exists());
    Ok(())
}

#[tokio::test]
async fn suggest_browses_absolute_paths() -> anyhow::Result<()> {
    let e = env().await?;
    let base = e.root.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let q = format!("{}/pr", base.display());
    let r = e.call("fs.suggest", json!({"query": q})).await?;
    assert_eq!(r[0]["name"], "proj");
    assert_eq!(r[0]["path"], e.root.to_string_lossy().as_ref());
    // Client only.
    let agent = agent(&e, "agt_a", &e.wid);
    let err = e
        .call_as(agent, "fs.suggest", json!({"query": "/"}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

/// A client on the owner account holding the `preset` grants.
fn preset_client(preset: &str) -> paseo_core::Caller {
    paseo_core::Caller::Client {
        name: preset.into(),
        account_id: paseo_core::auth::OWNER_ACCOUNT.into(),
        grants: paseo_core::permissions::preset(preset),
    }
}

/// A Viewer reads workspace files only: outside every workspace reading a
/// file or browsing directories needs `workspace.write` (docs/rs-accounts.md).
/// An Operator, who runs terminals as the host user anyway, reads as before.
#[tokio::test]
async fn host_reads_outside_workspaces_need_workspace_write() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::write(e.root.join("inside.txt"), "in")?;
    let secret = e.outside.join("id_ed25519");
    std::fs::write(&secret, "key")?;
    let outside = json!({"cwd": "/", "path": secret});
    let suggest = json!({"query": format!("{}/", e.outside.display())});
    let code = |r: paseo_core::ApiResult<serde_json::Value>| match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.code,
    };

    let trust_outside = json!({"path": e.outside});
    let viewer = preset_client("viewer");
    for (method, params) in [
        ("file.read", &outside),
        ("fs.suggest", &suggest),
        ("project.trust.status", &trust_outside),
        ("project.suggestions", &json!({})),
    ] {
        let r = e.call_as(viewer.clone(), method, params.clone()).await;
        assert_eq!(code(r), "forbidden", "viewer {method}");
    }
    for params in [
        json!({"cwd": e.root, "path": "inside.txt"}),
        json!({"workspace_id": e.wid, "path": "inside.txt"}),
    ] {
        let r = e.call_as(viewer.clone(), "file.read", params).await?;
        assert_eq!(r["text"], "in");
    }
    let r = e
        .call_as(
            viewer.clone(),
            "project.trust.status",
            json!({"path": e.root}),
        )
        .await?;
    assert_eq!(r["trusted"], true);

    let operator = preset_client("operator");
    let r = e.call_as(operator.clone(), "file.read", outside).await?;
    assert_eq!(r["text"], "key");
    for (method, params) in [
        ("fs.suggest", suggest),
        ("project.trust.status", trust_outside),
    ] {
        let r = e.call_as(operator.clone(), method, params).await;
        assert_eq!(code(r), "ok", "operator {method}");
    }
    Ok(())
}

#[tokio::test]
async fn entries_create_rename_duplicate_delete() -> anyhow::Result<()> {
    let e = env().await?;
    let p = |extra: Value| {
        let mut p = json!({"workspace_id": e.wid});
        if let (Some(p), Some(x)) = (p.as_object_mut(), extra.as_object()) {
            p.extend(x.clone());
        }
        p
    };
    let f = e
        .call(
            "fs.entry.create",
            p(json!({"path": "d/new.txt", "kind": "file"})),
        )
        .await?;
    assert_eq!(
        (f["path"].clone(), f["kind"].clone()),
        (json!("d/new.txt"), json!("file"))
    );
    assert!(f["mtime"].as_i64().unwrap_or_default() > 0);
    assert_eq!(
        e.code(
            "fs.entry.create",
            p(json!({"path": "d/new.txt", "kind": "dir"}))
        )
        .await,
        "conflict"
    );
    assert_eq!(
        e.code("fs.entry.create", p(json!({"path": "x", "kind": "pipe"})))
            .await,
        "bad_request"
    );
    e.call("fs.entry.create", p(json!({"path": "dir", "kind": "dir"})))
        .await?;
    assert!(e.root.join("dir").is_dir());

    let m = e
        .call(
            "fs.entry.rename",
            p(json!({"path": "d/new.txt", "to": "dir/moved.txt"})),
        )
        .await?;
    assert_eq!(m["path"], json!("dir/moved.txt"));
    assert!(!e.root.join("d/new.txt").exists());
    assert_eq!(
        e.code(
            "fs.entry.rename",
            p(json!({"path": "a.txt", "to": "dir/moved.txt"}))
        )
        .await,
        "conflict"
    );
    assert_eq!(
        e.code(
            "fs.entry.rename",
            p(json!({"path": "dir", "to": "dir/inner"}))
        )
        .await,
        "bad_request"
    );
    assert_eq!(
        e.code("fs.entry.rename", p(json!({"path": "nope", "to": "x"})))
            .await,
        "not_found"
    );

    let c1 = e
        .call("fs.entry.duplicate", p(json!({"path": "a.txt"})))
        .await?;
    let c2 = e
        .call("fs.entry.duplicate", p(json!({"path": "a.txt"})))
        .await?;
    assert_eq!(
        (c1["path"].clone(), c2["path"].clone()),
        (json!("a copy.txt"), json!("a copy 2.txt"))
    );
    assert_eq!(std::fs::read_to_string(e.root.join("a copy.txt"))?, "one\n");
    let dc = e
        .call("fs.entry.duplicate", p(json!({"path": "dir"})))
        .await?;
    assert_eq!(dc["path"], json!("dir copy"));
    assert!(e.root.join("dir copy/moved.txt").is_file());
    let named = e
        .call(
            "fs.entry.duplicate",
            p(json!({"path": "a.txt", "to": "sub/b.txt"})),
        )
        .await?;
    assert_eq!(named["path"], json!("sub/b.txt"));
    assert_eq!(
        e.code(
            "fs.entry.duplicate",
            p(json!({"path": "dir", "to": "dir/again"}))
        )
        .await,
        "bad_request"
    );

    // A symlink pointing out is handled as a link: copied and deleted, never followed.
    std::fs::write(e.outside.join("secret"), "s")?;
    std::os::unix::fs::symlink(&e.outside, e.root.join("out"))?;
    let lc = e
        .call("fs.entry.duplicate", p(json!({"path": "out"})))
        .await?;
    assert_eq!(lc["kind"], json!("symlink"));
    e.call("fs.entry.delete", p(json!({"path": "out copy"})))
        .await?;
    e.call("fs.entry.delete", p(json!({"path": "out"}))).await?;
    assert!(e.outside.join("secret").exists());

    e.call("fs.entry.delete", p(json!({"path": "dir copy"})))
        .await?;
    assert!(!e.root.join("dir copy").exists());
    assert_eq!(
        e.code("fs.entry.delete", p(json!({"path": "dir copy"})))
            .await,
        "not_found"
    );

    // Escapes, the root and .git.
    std::fs::create_dir_all(e.root.join(".git"))?;
    std::os::unix::fs::symlink(&e.outside, e.root.join("out2"))?;
    for (m, extra, code) in [
        (
            "fs.entry.create",
            json!({"path": "../x", "kind": "file"}),
            "forbidden",
        ),
        (
            "fs.entry.create",
            json!({"path": "out2/x", "kind": "file"}),
            "forbidden",
        ),
        (
            "fs.entry.create",
            json!({"path": ".git/x", "kind": "file"}),
            "forbidden",
        ),
        (
            "fs.entry.rename",
            json!({"path": "a.txt", "to": "../x"}),
            "forbidden",
        ),
        (
            "fs.entry.rename",
            json!({"path": "a.txt", "to": "out2/x"}),
            "forbidden",
        ),
        (
            "fs.entry.rename",
            json!({"path": "out2/secret", "to": "s"}),
            "forbidden",
        ),
        (
            "fs.entry.duplicate",
            json!({"path": "out2/secret"}),
            "forbidden",
        ),
        (
            "fs.entry.delete",
            json!({"path": "out2/secret"}),
            "forbidden",
        ),
        ("fs.entry.delete", json!({"path": "."}), "bad_request"),
        ("fs.entry.delete", json!({"path": "../proj"}), "bad_request"),
        ("fs.entry.delete", json!({"path": ".git"}), "forbidden"),
        (
            "fs.entry.delete",
            json!({"path": "/etc/passwd"}),
            "forbidden",
        ),
    ] {
        assert_eq!(e.code(m, p(extra.clone())).await, code, "{m} {extra}");
    }
    assert!(e.outside.join("secret").exists());
    assert!(!e.outside.join("x").exists());
    assert!(e.root.join(".git").exists() && e.root.join("a.txt").exists());
    Ok(())
}

#[tokio::test]
async fn list_and_read_carry_mtime() -> anyhow::Result<()> {
    let e = env().await?;
    let list = e.call("file.list", json!({"workspace_id": e.wid})).await?;
    let a = list
        .as_array()
        .and_then(|l| l.iter().find(|x| x["name"] == "a.txt").cloned())
        .unwrap_or_default();
    let mtime = a["mtime"].as_i64().unwrap_or_default();
    assert!(mtime > 1_700_000_000_000, "{a}");
    let r = e
        .call("file.read", json!({"workspace_id": e.wid, "path": "a.txt"}))
        .await?;
    assert_eq!(r["mtime"].as_i64(), Some(mtime));
    Ok(())
}

#[tokio::test]
async fn file_subscription_follows_changes_until_deleted() -> anyhow::Result<()> {
    use futures::StreamExt;
    use paseo_core::SubEvent;
    let e = env().await?;
    let params = json!({"workspace_id": e.wid, "path": "a.txt"});
    let mut sub = e
        .ctx
        .subscribe_local(client(), "fs.file", params.clone(), None)
        .await?;
    assert_eq!(
        sub.snapshot.as_ref().map(|s| s["text"].clone()),
        Some(json!("one\n"))
    );
    // An atomic write (temp file + rename) is seen.
    e.call(
        "file.write",
        json!({"workspace_id": e.wid, "path": "a.txt", "text": "two\n"}),
    )
    .await?;
    let next = tokio::time::timeout(Duration::from_secs(10), sub.events.next()).await?;
    match next {
        Some(SubEvent::Delta { seq, delta }) => {
            assert_eq!(seq, 1);
            assert_eq!(delta["text"], json!("two\n"));
        }
        _ => panic!("expected a delta"),
    }
    std::fs::remove_file(e.root.join("a.txt"))?;
    let next = tokio::time::timeout(Duration::from_secs(10), sub.events.next()).await?;
    assert!(
        matches!(next, Some(SubEvent::Closed(ref err)) if err.code == "not_found"),
        "expected closed(not_found)"
    );
    // Outside paths are refused.
    let bad = json!({"workspace_id": e.wid, "path": "../x"});
    let err = e
        .ctx
        .subscribe_local(client(), "fs.file", bad, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn symlinks_into_dot_git_are_refused() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::create_dir_all(e.root.join(".git/hooks"))?;
    std::os::unix::fs::symlink(".git", e.root.join("gitlink"))?;
    std::os::unix::fs::symlink(".git/hooks", e.root.join("hooklink"))?;
    let hook = |path: &str| json!({"workspace_id": e.wid, "path": path, "text": "#!/bin/sh\n"});
    for path in [
        "gitlink/hooks/pre-commit",
        "hooklink/pre-commit",
        "gitlink/config",
        "gitlink",
    ] {
        assert_eq!(
            e.code("file.write", hook(path)).await,
            "forbidden",
            "{path}"
        );
    }
    let entry = |path: &str| json!({"workspace_id": e.wid, "path": path, "kind": "file"});
    assert_eq!(
        e.code("fs.entry.create", entry("gitlink/hooks/post-checkout"))
            .await,
        "forbidden"
    );
    std::fs::write(e.root.join(".git/hooks/existing"), "x")?;
    let p = |path: &str| json!({"workspace_id": e.wid, "path": path});
    assert_eq!(
        e.code("fs.entry.delete", p("gitlink/hooks/existing")).await,
        "forbidden"
    );
    assert_eq!(
        e.code(
            "fs.entry.rename",
            json!({"workspace_id": e.wid, "path": "a.txt", "to": "hooklink/pre-push"})
        )
        .await,
        "forbidden"
    );
    assert!(!e.root.join(".git/hooks/pre-commit").exists());
    assert!(!e.root.join(".git/hooks/pre-push").exists());
    assert!(e.root.join(".git/hooks/existing").exists());
    // The symlink itself is an ordinary entry: it can be removed.
    e.call("fs.entry.delete", p("gitlink")).await?;
    assert!(e.root.join(".git").is_dir());
    Ok(())
}

#[tokio::test]
async fn write_if_mtime_is_compare_and_swap() -> anyhow::Result<()> {
    let e = env().await?;
    let mtime = |v: &Value| v["mtime"].as_i64().unwrap_or_default();
    let read = e
        .call("file.read", json!({"workspace_id": e.wid, "path": "a.txt"}))
        .await?;
    let w = |text: &str, if_mtime: i64| json!({"workspace_id": e.wid, "path": "a.txt", "text": text, "if_mtime": if_mtime});
    // A stale mtime: conflict with the current one in data, file untouched.
    let err = e
        .call("file.write", w("stale", mtime(&read) - 1000))
        .await
        .err();
    assert_eq!(err.as_ref().map(|e| e.code.as_str()), Some("conflict"));
    let data = err.and_then(|e| e.data).unwrap_or_default();
    assert_eq!(data["mtime"], read["mtime"]);
    assert_eq!(std::fs::read_to_string(e.root.join("a.txt"))?, "one\n");
    // The current mtime: written.
    e.call("file.write", w("fresh", mtime(&read))).await?;
    assert_eq!(std::fs::read_to_string(e.root.join("a.txt"))?, "fresh");
    // A missing file never matches, and no temp file is left behind.
    let missing = json!({"workspace_id": e.wid, "path": "nope.txt", "text": "x", "if_mtime": 1});
    assert_eq!(e.code("file.write", missing).await, "conflict");
    assert!(!e.root.join("nope.txt").exists());
    let leftovers: Vec<_> = std::fs::read_dir(&e.root)?
        .flatten()
        .filter(|d| d.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    Ok(())
}

async fn socket(e: &Env) -> anyhow::Result<(String, Client)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(e.ctx.clone(), listener));
    let (_, token) = e.ctx.auth.issue_client("phone").await?;
    Ok((base, Client::connect(&url, &token).await?))
}

#[tokio::test]
async fn download_token_serves_the_file_once_over_http() -> anyhow::Result<()> {
    let e = env().await?;
    let (base, _c) = socket(&e).await?;
    std::fs::create_dir_all(e.root.join("docs"))?;
    std::fs::write(e.root.join("docs/report é.pdf"), b"%PDF-1.4 hello")?;
    let t = e
        .call(
            "file.download_token",
            json!({"workspace_id": e.wid, "path": "docs/report é.pdf"}),
        )
        .await?;
    assert_eq!(t["file_name"], "report é.pdf");
    assert_eq!(t["mime_type"], "application/pdf");
    assert_eq!(t["size"], 14);
    assert_eq!(t["path"], "docs/report é.pdf");
    let url = format!("{base}{}", t["url"].as_str().unwrap_or_default());
    assert!(url.contains("/api/files/download?token="), "{url}");

    // No client token needed: the download token is the capability.
    let http = reqwest::Client::new();
    let res = http.get(&url).send().await?;
    assert_eq!(res.status(), 200);
    let header = |name: &str| {
        res.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(header("content-type"), "application/pdf");
    assert_eq!(header("content-length"), "14");
    assert_eq!(
        header("content-disposition"),
        "attachment; filename=\"report _.pdf\"; filename*=UTF-8''report%20%C3%A9.pdf"
    );
    assert_eq!(res.bytes().await?.as_ref(), b"%PDF-1.4 hello");

    // Single use; unknown and missing tokens.
    assert_eq!(http.get(&url).send().await?.status(), 403);
    let bogus = format!("{base}/api/files/download?token=nope");
    assert_eq!(http.get(&bogus).send().await?.status(), 403);
    let none = format!("{base}/api/files/download");
    assert_eq!(http.get(&none).send().await?.status(), 400);

    // A file deleted after the token was issued is a 404.
    std::fs::write(e.root.join("gone.txt"), "x")?;
    let t = e
        .call(
            "file.download_token",
            json!({"workspace_id": e.wid, "path": "gone.txt"}),
        )
        .await?;
    std::fs::remove_file(e.root.join("gone.txt"))?;
    let url = format!("{base}{}", t["url"].as_str().unwrap_or_default());
    assert_eq!(http.get(&url).send().await?.status(), 404);

    // Escapes, .git (directly or through a symlink), missing files and dirs.
    std::fs::create_dir_all(e.root.join(".git"))?;
    std::fs::write(e.root.join(".git/config"), "secret")?;
    std::os::unix::fs::symlink(".git", e.root.join("gitlink"))?;
    std::fs::write(e.outside.join("o.txt"), "o")?;
    std::os::unix::fs::symlink(e.outside.join("o.txt"), e.root.join("out.txt"))?;
    let code = |path: &str| {
        e.code(
            "file.download_token",
            json!({"workspace_id": e.wid, "path": path}),
        )
    };
    assert_eq!(code(".git/config").await, "forbidden");
    assert_eq!(code("gitlink/config").await, "forbidden");
    assert_eq!(code("../x").await, "forbidden");
    assert_eq!(code("out.txt").await, "forbidden");
    assert_eq!(code("missing.txt").await, "not_found");
    assert_eq!(code("docs").await, "bad_request");
    // file.download shares the rules.
    let chunk = |path: &str| {
        e.code(
            "file.download",
            json!({"workspace_id": e.wid, "path": path}),
        )
    };
    assert_eq!(chunk(".git/config").await, "forbidden");
    assert_eq!(chunk("gitlink/config").await, "forbidden");
    assert_eq!(chunk("out.txt").await, "forbidden");
    // Agents cannot mint tokens.
    let err = e
        .call_as(
            agent(&e, "a1", &e.wid),
            "file.download_token",
            json!({"workspace_id": e.wid, "path": "a.txt"}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn upload_without_workspace_is_staged_under_home() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, c) = socket(&e).await?;
    let r = c
        .call(
            "file.upload",
            json!({"path": "../../shot: 1.png", "size": 4}),
            None,
        )
        .await?;
    let channel = r["channel"].as_u64().unwrap_or_default() as u16;
    c.upload(channel, b"\x89PNG".to_vec().into(), true).await?;
    let done = c
        .call("file.upload.finish", json!({"upload": r["upload"]}), None)
        .await?;
    let upload = r["upload"].as_str().unwrap_or_default();
    let home = &e.ctx.config.home;
    let expected = home.join("uploads").join(upload).join("shot_ 1.png");
    assert_eq!(done, json!({"path": expected, "size": 4}));
    assert_eq!(std::fs::read(&expected)?, b"\x89PNG");

    // A short staged upload leaves no directory behind.
    let r = c
        .call("file.upload", json!({"path": "x.txt", "size": 5}), None)
        .await?;
    let channel = r["channel"].as_u64().unwrap_or_default() as u16;
    c.upload(channel, b"ab".to_vec().into(), true).await?;
    let err = c
        .call("file.upload.finish", json!({"upload": r["upload"]}), None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    let staged = home
        .join("uploads")
        .join(r["upload"].as_str().unwrap_or_default());
    assert!(!staged.exists());
    Ok(())
}

#[tokio::test]
async fn upload_if_mtime_cleanup_and_recheck() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, c) = socket(&e).await?;
    let channel = |r: &Value| r["channel"].as_u64().unwrap_or_default() as u16;
    let finish = |r: &Value| json!({"upload": r["upload"]});

    // `if_mtime` alone replaces the file it names (overwrite defaults to false).
    let read = e
        .call("file.read", json!({"workspace_id": e.wid, "path": "a.txt"}))
        .await?;
    let r = c
        .call(
            "file.upload",
            json!({"workspace_id": e.wid, "path": "a.txt", "size": 3, "if_mtime": read["mtime"]}),
            None,
        )
        .await?;
    c.upload(channel(&r), b"new".to_vec().into(), true).await?;
    c.call("file.upload.finish", finish(&r), None).await?;
    assert_eq!(std::fs::read(e.root.join("a.txt"))?, b"new");

    // A failed upload removes the directories it created.
    let r = c
        .call(
            "file.upload",
            json!({"workspace_id": e.wid, "path": "fresh/deep/x.bin", "size": 4}),
            None,
        )
        .await?;
    assert!(e.root.join("fresh/deep").is_dir());
    c.upload(channel(&r), b"x".to_vec().into(), true).await?;
    let err = c.call("file.upload.finish", finish(&r), None).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    assert!(!e.root.join("fresh").exists());

    // A directory swapped for a symlink out of the workspace mid-upload.
    std::fs::create_dir(e.root.join("sub"))?;
    let r = c
        .call(
            "file.upload",
            json!({"workspace_id": e.wid, "path": "sub/x.bin", "size": 4}),
            None,
        )
        .await?;
    c.upload(channel(&r), b"ab".to_vec().into(), false).await?;
    // Swap only once the temp file exists in `sub`.
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::read_dir(e.root.join("sub"))?.next().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    std::fs::rename(e.root.join("sub"), e.root.join("sub-moved"))?;
    std::os::unix::fs::symlink(&e.outside, e.root.join("sub"))?;
    c.upload(channel(&r), b"cd".to_vec().into(), true).await?;
    let err = c.call("file.upload.finish", finish(&r), None).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    assert!(!e.outside.join("x.bin").exists());
    assert!(!e.root.join("sub-moved/x.bin").exists());
    // The temp file went too, though its directory moved.
    let left: Vec<_> = std::fs::read_dir(e.root.join("sub-moved"))?.collect();
    assert!(left.is_empty(), "left behind: {left:?}");
    assert_eq!(std::fs::read_dir(&e.outside)?.count(), 0);

    // `.GIT` is `.git` on case-insensitive filesystems.
    let hook = json!({"workspace_id": e.wid, "path": ".GIT/hooks/pre-commit", "text": "x"});
    assert_eq!(e.code("file.write", hook).await, "forbidden");
    Ok(())
}

#[tokio::test]
async fn list_reports_a_symlinked_files_target_size_and_mtime() -> anyhow::Result<()> {
    let e = env().await?;
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::options()
        .write(true)
        .open(e.root.join("a.txt"))?
        .set_modified(old)?;
    // The link's own size (5, "a.txt") and mtime (now) differ from the file's.
    std::os::unix::fs::symlink("a.txt", e.root.join("link.txt"))?;
    let list = e.call("file.list", json!({"workspace_id": e.wid})).await?;
    let find = |name: &str| {
        list.as_array()
            .and_then(|l| l.iter().find(|x| x["name"] == name).cloned())
            .unwrap_or_default()
    };
    let (file, link) = (find("a.txt"), find("link.txt"));
    assert_eq!(file["size"], json!(4), "{file}");
    assert_eq!(file["mtime"], json!(1_700_000_000_000_i64), "{file}");
    assert_eq!(link["kind"], json!("symlink"), "{link}");
    assert_eq!(link["size"], file["size"], "{link}");
    assert_eq!(link["mtime"], file["mtime"], "{link}");
    Ok(())
}

/// Upstream filesystem.e2e "keeps whitespace in existing file names
/// distinct": a listed name is used exactly, leading and trailing spaces too.
#[tokio::test]
async fn keeps_whitespace_in_existing_file_names_distinct() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::write(e.root.join("notes.txt"), "original")?;
    std::fs::write(e.root.join(" notes.txt"), "draft")?;
    std::fs::write(e.root.join("notes.txt "), "copy")?;
    let list = e
        .call("file.list", json!({"cwd": e.root, "path": "."}))
        .await?;
    let size = |path: &str| {
        list.as_array()
            .and_then(|l| l.iter().find(|x| x["path"] == path))
            .map(|x| x["size"].clone())
    };
    assert_eq!(size("notes.txt"), Some(json!(8)), "{list}");
    assert_eq!(size(" notes.txt"), Some(json!(5)), "{list}");
    assert_eq!(size("notes.txt "), Some(json!(4)), "{list}");
    let draft = e
        .call("file.read", json!({"cwd": e.root, "path": " notes.txt"}))
        .await?;
    assert_eq!(draft["text"], json!("draft"), "{draft}");
    let by_id = e
        .call(
            "file.read",
            json!({"workspace_id": e.wid, "path": "notes.txt "}),
        )
        .await?;
    assert_eq!(by_id["text"], json!("copy"), "{by_id}");
    e.call(
        "fs.entry.delete",
        json!({"cwd": e.root, "path": "notes.txt "}),
    )
    .await?;
    assert!(!e.root.join("notes.txt ").exists());
    assert!(e.root.join(" notes.txt").exists() && e.root.join("notes.txt").exists());
    e.call(
        "file.write",
        json!({"workspace_id": e.wid, "path": " notes.txt", "text": "edited"}),
    )
    .await?;
    assert_eq!(
        std::fs::read_to_string(e.root.join(" notes.txt"))?,
        "edited"
    );
    assert_eq!(
        std::fs::read_to_string(e.root.join("notes.txt"))?,
        "original"
    );
    Ok(())
}

/// Upstream `service.posix.test.ts` "lists symlinks to directories as
/// directories"; links out of the workspace and dangling links are left out,
/// as the TS daemon leaves them out.
#[tokio::test]
async fn list_reports_a_symlinked_directory_as_a_directory() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::create_dir_all(e.root.join("private/tmp"))?;
    std::fs::write(e.root.join("private/tmp/inside.txt"), "inside\n")?;
    std::fs::write(e.root.join("notes.txt"), "notes\n")?;
    std::os::unix::fs::symlink("private/tmp", e.root.join("tmp"))?;
    std::os::unix::fs::symlink("notes.txt", e.root.join("notes-link.txt"))?;
    std::os::unix::fs::symlink(&e.outside, e.root.join("out"))?;
    std::os::unix::fs::symlink("missing.txt", e.root.join("dangling.txt"))?;
    let list = e.call("file.list", json!({"workspace_id": e.wid})).await?;
    let kind = |name: &str| {
        list.as_array()
            .and_then(|l| l.iter().find(|x| x["name"] == name))
            .map(|x| x["kind"].clone())
    };
    assert_eq!(kind("tmp"), Some(json!("dir")), "{list}");
    assert_eq!(kind("private"), Some(json!("dir")), "{list}");
    assert_ne!(kind("notes-link.txt"), Some(json!("dir")), "{list}");
    assert_eq!(kind("out"), None, "{list}");
    assert_eq!(kind("dangling.txt"), None, "{list}");
    let nested = e
        .call("file.list", json!({"workspace_id": e.wid, "path": "tmp"}))
        .await?;
    assert_eq!(nested[0]["name"], json!("inside.txt"), "{nested}");
    assert_eq!(nested[0]["path"], json!("tmp/inside.txt"), "{nested}");
    assert_eq!(nested.as_array().map(Vec::len), Some(1), "{nested}");
    Ok(())
}

/// Outside every workspace a client reads any file but daemon state, as the
/// TypeScript daemon allows (chat links to `/tmp` previews and provider image
/// outputs); agents keep workspace scope.
#[tokio::test]
async fn clients_read_files_outside_workspaces_but_not_daemon_state() -> anyhow::Result<()> {
    let e = env().await?;
    let preview = e.outside.join("preview.png");
    std::fs::write(&preview, b"\x89PNG\0preview")?;
    let read = e
        .call("file.read", json!({"cwd":"/","path":preview}))
        .await?;
    assert_eq!(read["binary"], true);
    let err = e
        .call_as(
            agent(&e, "agt_a", &e.wid),
            "file.read",
            json!({"cwd":"/","path":preview}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    let home = daemon_home(&e, &["config.toml", "paseo-attachments/img.png"])?;
    // A link outside the home does not reach into it.
    let link = e.outside.join("link.toml");
    std::os::unix::fs::symlink(home.join("config.toml"), &link)?;
    let operator = preset_client("operator");
    for path in [home.join("config.toml"), link] {
        let read = json!({"cwd":"/","path":path});
        assert_eq!(code_as(&e, &operator, "file.read", read).await, "forbidden");
    }
    let image = json!({"cwd":"/","path":home.join("paseo-attachments/img.png")});
    let read = e.call_as(operator, "file.read", image).await?;
    assert_eq!(read["text"], "data");
    Ok(())
}

/// `ok`, or the code of the error `caller` gets.
async fn code_as(e: &Env, caller: &paseo_core::Caller, method: &str, params: Value) -> String {
    let res = e.call_as(caller.clone(), method, params).await;
    res.map_or_else(|err| err.code, |_| "ok".into())
}

/// Creates `files` under the daemon's home, each holding `data`.
fn daemon_home(e: &Env, files: &[&str]) -> anyhow::Result<PathBuf> {
    for file in files {
        let path = e.ctx.config.home.join(file);
        std::fs::create_dir_all(path.parent().context("no parent")?)?;
        std::fs::write(path, "data")?;
    }
    Ok(std::fs::canonicalize(&e.ctx.config.home)?)
}

fn names(listed: &Value) -> Vec<&str> {
    let entries = listed.as_array().into_iter().flatten();
    entries.filter_map(|entry| entry["name"].as_str()).collect()
}

/// This daemon's credentials: its tokens, keys and sockets, and the databases
/// that hold more of them.
const SECRETS: &[&str] = &[
    "cli-token",
    "desktop-token",
    "relay-keypair.json",
    "remotes.json",
    "et-tokens.json",
    "lan/key.pem",
    "agent-holder/endpoint.json",
    "paseo.db",
    "paseo.db-wal",
    "agent-runtime/paseo.db",
    "upgrade/upg_1.failed.db",
    ".paseo-tmp-1f.tmp",
];

/// As in TS `daemon-state-guard.ts`: an owner uses the daemon's own files, such
/// as the build pool's `limits.json`, but no client gets its credentials.
#[tokio::test]
async fn owners_use_daemon_files_but_not_its_secrets() -> anyhow::Result<()> {
    let e = env().await?;
    let home = daemon_home(&e, SECRETS)?;
    daemon_home(
        &e,
        &[
            "build-pool/limits.json",
            "agent-runtime/holder.log",
            "plans/p.md",
        ],
    )?;
    let limits = home.join("build-pool/limits.json");
    let operator = preset_client("operator");
    for target in [
        json!({"cwd":home.join("build-pool"),"path":"limits.json"}),
        json!({"cwd":"/","path":limits}),
    ] {
        for method in ["file.read", "file.download", "file.download_token"] {
            e.call(method, target.clone()).await?;
            let refused = code_as(&e, &operator, method, target.clone()).await;
            assert_eq!(refused, "forbidden", "{method}");
        }
        let watch = e.ctx.subscribe_local(client(), "fs.file", target, None);
        let snapshot = watch.await?.snapshot.unwrap_or_default();
        assert_eq!(snapshot["text"], "data");
    }
    let write = json!({"cwd":home,"path":"build-pool/limits.json","text":"{}"});
    e.call("file.write", write).await?;
    assert_eq!(std::fs::read_to_string(&limits)?, "{}");
    let plan = json!({"cwd":home,"path":"plans/p.md"});
    e.call_as(operator, "file.read", plan).await?;

    let link = e.outside.join("link");
    for secret in SECRETS {
        std::os::unix::fs::symlink(home.join(secret), &link)?;
        for target in [
            json!({"cwd":home,"path":secret,"text":"x"}),
            json!({"cwd":"/","path":link,"text":"x"}),
        ] {
            for method in ["file.read", "file.download", "file.write"] {
                assert_eq!(
                    e.code(method, target.clone()).await,
                    "forbidden",
                    "{secret}"
                );
            }
            let watch = e.ctx.subscribe_local(client(), "fs.file", target, None);
            let refused = watch.await.err().map(|err| err.code);
            assert_eq!(refused.as_deref(), Some("forbidden"), "{secret}");
        }
        std::fs::remove_file(&link)?;
        assert_eq!(std::fs::read_to_string(home.join(secret))?, "data");
    }
    let listed = e.call("file.list", json!({"cwd":home})).await?;
    let shown = ["agent-runtime", "build-pool", "plans", "upgrade"];
    assert_eq!(names(&listed), shown, "{listed}");
    let listed = e.call("file.list", json!({"cwd":home,"path":"agent-runtime"}));
    assert_eq!(names(&listed.await?), ["holder.log"]);
    let found = e
        .call("file.search", json!({"cwd":home,"query":""}))
        .await?;
    let found: Vec<String> = serde_json::from_value(found)?;
    assert_eq!(found.len(), 3, "{found:?}");
    Ok(())
}

/// The TypeScript daemon's home on the same host follows the same rule. None of
/// these names exists, so nothing is read from a real home.
#[tokio::test]
async fn the_typescript_daemon_home_is_guarded_too() -> anyhow::Result<()> {
    let e = env().await?;
    for (preset, name, code) in [
        ("owner", "hosts.json.no-such-file", "forbidden"),
        ("owner", "no-such-file", "not_found"),
        ("operator", "no-such-file", "forbidden"),
        ("operator", "plans/no-such-file", "not_found"),
    ] {
        let file = json!({"cwd":"~","path":format!(".paseo/{name}")});
        let got = code_as(&e, &preset_client(preset), "file.download", file).await;
        assert_eq!(got, code, "{preset} {name}");
    }
    Ok(())
}

/// Credentials cannot be planted, replaced or carried off by entry calls either.
#[tokio::test]
async fn entry_calls_leave_daemon_secrets_in_place() -> anyhow::Result<()> {
    let e = env().await?;
    let home = daemon_home(&e, &["config.toml", "agent-runtime/paseo.db", "logs/a.log"])?;
    for (method, params) in [
        ("fs.entry.create", json!({"path":"cli-token","kind":"file"})),
        (
            "fs.entry.create",
            json!({"path":"","name":"cli-token","kind":"file"}),
        ),
        (
            "fs.entry.rename",
            json!({"path":"config.toml","to":"cli-token"}),
        ),
        (
            "fs.entry.rename",
            json!({"path":"config.toml","name":"cli-token"}),
        ),
        (
            "fs.entry.duplicate",
            json!({"path":"config.toml","to":"cli-token"}),
        ),
        ("fs.entry.duplicate", json!({"path":"agent-runtime"})),
        ("fs.entry.delete", json!({"path":"agent-runtime"})),
    ] {
        let mut params = params;
        params["cwd"] = json!(home);
        assert_eq!(
            e.code(method, params.clone()).await,
            "forbidden",
            "{params}"
        );
    }
    let whole = json!({"cwd":home.parent(),"path":home.file_name().and_then(|n| n.to_str())});
    assert_eq!(e.code("fs.entry.delete", whole).await, "forbidden");
    assert!(!home.join("cli-token").exists());
    assert!(home.join("agent-runtime/paseo.db").exists());
    e.call("fs.entry.delete", json!({"cwd":home,"path":"logs"}))
        .await?;
    assert!(!home.join("logs").exists());
    Ok(())
}

/// The rule holds whatever directory names the file, as in TS: a workspace
/// that contains the daemon's home does not open it.
#[tokio::test]
async fn a_workspace_around_the_daemon_home_does_not_open_it() -> anyhow::Result<()> {
    let e = env().await?;
    let home = daemon_home(&e, &["cli-token", "config.toml", "plans/p.md"])?;
    let opened = e
        .call("project.open", json!({"path":home.parent()}))
        .await?;
    let wid = opened["workspace"]["id"].as_str().context("no id")?;
    let dir = home.file_name().and_then(|n| n.to_str()).context("name")?;
    let at = |path: &str| json!({"workspace_id":wid,"path":format!("{dir}/{path}")});
    for caller in [preset_client("viewer"), agent(&e, "agt_a", wid)] {
        for path in ["cli-token", "config.toml"] {
            let refused = code_as(&e, &caller, "file.read", at(path)).await;
            assert_eq!(refused, "forbidden", "{path}");
        }
        e.call_as(caller.clone(), "file.read", at("plans/p.md"))
            .await?;
        let root = json!({"workspace_id":wid});
        let listed = e.call_as(caller, "file.list", root).await?;
        assert!(!names(&listed).contains(&dir), "{listed}");
    }
    assert_eq!(e.code("file.read", at("cli-token")).await, "forbidden");
    assert_eq!(
        e.call("file.read", at("config.toml")).await?["text"],
        "data"
    );
    let whole = json!({"workspace_id":wid,"path":dir});
    assert_eq!(e.code("fs.entry.duplicate", whole).await, "forbidden");
    Ok(())
}

#[tokio::test]
async fn session_scope_filters_directories_and_checks_resolved_file_targets() -> anyhow::Result<()>
{
    use paseo_core::clients::{ClientRegistry, Identity};
    use std::sync::Arc;
    let e = Setup {
        git: false,
        files: &[("note", "ok")],
        ..Setup::default()
    }
    .build_with(paseo_core::access::register)
    .await?;
    let (project, workspace) = e.open().await?;
    let second = tempfile::tempdir()?;
    std::fs::write(second.path().join("note"), "outside")?;
    e.call("project.open", json!({"path":second.path()}))
        .await?;
    let registry = Arc::new(ClientRegistry::default());
    e.ctx.services.put(registry.clone());
    let id = registry.allocate();
    let guard = registry.register_as(
        id,
        Identity {
            principal: "test",
            account_id: Some("owner"),
            credential_id: None,
        },
        &Default::default(),
        "local socket",
    );
    let session = e.ctx.for_connection(&guard);
    let owner = client();
    let call = |method: &'static str, params| session.call(&owner, None, method, params);
    let prior = session.watch_session_scope();
    call(
        "access.session.set_scope",
        json!({"sessionId":id.to_string(),"scope":{
            "projectIds":[project],"workspaceIds":[workspace],"pathPrefixes":[e.repo]
        }}),
    )
    .await?;
    assert!(prior.invalidated());
    assert!(!session.watch_session_scope().invalidated());
    for (method, expected) in [("workspace.list", &workspace), ("project.list", &project)] {
        let rows = call(method, json!({})).await?;
        assert_eq!(rows.as_array().map(Vec::len), Some(1));
        assert_eq!(rows[0]["id"], expected.as_str());
    }
    let page = call("workspace.list", json!({"limit": 20})).await?;
    assert_eq!(page["total_count"], 1, "counts nothing outside the scope");
    assert_eq!(
        call("file.read", json!({"cwd":e.repo,"path":"note"})).await?["text"],
        "ok"
    );
    for path in [second.path().join("note"), e.repo.join("../note")] {
        let res = call("file.read", json!({"cwd":e.repo,"path":path})).await;
        assert!(matches!(res,Err(e) if e.code=="forbidden"));
    }
    Ok(())
}
