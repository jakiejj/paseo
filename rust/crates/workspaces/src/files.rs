//! File explorer: list, read and fuzzy search inside a workspace (spec 3.9).

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use paseo_core::{ApiError, ApiResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const READ_CAP: u64 = 5 * 1024 * 1024;
/// Stop walking huge trees; search is for picking a file, not indexing.
const SEARCH_WALK_CAP: usize = 200_000;

/// Canonical `root` and `rel` joined to it with `.`/`..` folded, rejecting
/// anything that lexically leaves the root. Nothing past the root has to exist.
pub(crate) fn lexical(root: &Path, rel: Option<&str>) -> ApiResult<(PathBuf, PathBuf)> {
    let root = std::fs::canonicalize(root)
        .map_err(|e| ApiError::not_found(format!("workspace directory: {e}")))?;
    // Exact: a listed name can start or end with whitespace (TS keeps it too).
    let rel = rel.unwrap_or("");
    let joined = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        root.join(rel)
    };
    let lexical = normalize(&joined);
    if !lexical.starts_with(&root) {
        return Err(ApiError::forbidden("path is outside the workspace"));
    }
    Ok((root, lexical))
}

pub(crate) fn normalize(joined: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    lexical
}

/// Resolve `rel` inside `root`, rejecting anything that escapes it, symlinks included.
pub fn resolve(root: &Path, rel: Option<&str>) -> ApiResult<PathBuf> {
    // Lexical check first so a non-existent `../x` gets the same answer as an existing one.
    let (root, lexical) = lexical(root, rel)?;
    let real = std::fs::canonicalize(&lexical)
        .map_err(|e| ApiError::not_found(format!("{}: {e}", rel.unwrap_or(""))))?;
    if !real.starts_with(&root) {
        return Err(ApiError::forbidden("path is outside the workspace"));
    }
    Ok(real)
}

pub(crate) fn rel_of(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Entry {
    pub name: String,
    /// Relative to the workspace root.
    pub path: String,
    /// `file`, `dir` or `symlink`; a symlink to a directory in the workspace
    /// is a `dir`.
    pub kind: String,
    /// For a symlink to a file in the workspace, of that file (as `file.read`
    /// reports it); for any other symlink, of the link itself.
    pub size: u64,
    /// Last modification, ms since the epoch. For a symlink to a file in the
    /// workspace, the file's: writes through the link replace that file, so
    /// this is what `if_mtime` compares against.
    pub mtime: i64,
}

/// Modification time in ms since the epoch; 0 when the platform has none.
pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Kind and metadata of an entry, not following a final symlink for the
/// kind, except that a symlink to a directory inside `root` (and outside
/// `.git`) is a `dir`, as the TS daemon lists it. A symlink to a file inside
/// `root` reports that file's size and mtime; nothing outside the workspace
/// is described.
pub(crate) fn entry_of(root: &Path, path: &Path) -> ApiResult<Entry> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| ApiError::not_found(format!("{}: {e}", rel_of(root, path))))?;
    let target = if meta.is_symlink() {
        std::fs::canonicalize(path)
            .ok()
            .filter(|real| real.starts_with(root) && !crate::fileops::under_git(root, real))
            .and_then(|real| std::fs::metadata(real).ok())
            .filter(|m| m.is_file() || m.is_dir())
    } else {
        None
    };
    let kind = match &target {
        Some(target) if target.is_dir() => "dir",
        _ if meta.is_symlink() => "symlink",
        _ if meta.is_dir() => "dir",
        _ => "file",
    };
    let stat = target.unwrap_or(meta);
    Ok(Entry {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: rel_of(root, path),
        kind: kind.into(),
        size: stat.len(),
        mtime: mtime_ms(&stat),
    })
}

pub fn list(root: &Path, rel: Option<&str>) -> ApiResult<Vec<Entry>> {
    let dir = resolve(root, rel)?;
    // Children keep the path they were asked by, through a symlinked directory too.
    let (root, requested) = lexical(root, rel)?;
    let mut out = vec![];
    for e in std::fs::read_dir(&dir)
        .map_err(|e| ApiError::bad_request(format!("not a directory: {e}")))?
    {
        let Ok(e) = e else { continue };
        if e.file_name() == ".git" || e.file_name() == ".jj" {
            continue;
        }
        // As in TS, dangling links and links out of the workspace are not listed.
        if e.file_type().is_ok_and(|t| t.is_symlink())
            && !std::fs::canonicalize(e.path()).is_ok_and(|real| real.starts_with(&root))
        {
            continue;
        }
        if let Ok(mut entry) = entry_of(&root, &e.path()) {
            entry.path = rel_of(&root, &requested.join(e.file_name()));
            out.push(entry);
        }
    }
    out.sort_by(|a, b| {
        (a.kind != "dir", a.name.to_lowercase()).cmp(&(b.kind != "dir", b.name.to_lowercase()))
    });
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FileContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    pub size: u64,
    pub binary: bool,
    /// Last modification, ms since the epoch.
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_modified: bool,
}

// Match fileRevision in the TypeScript file explorer. Milliseconds alone
// miss same-size rewrites and replacements preserving the timestamp.
pub(crate) fn revision(meta: &std::fs::Metadata) -> String {
    #[cfg(unix)]
    let (dev, ino, ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.dev(),
            meta.ino(),
            i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        )
    };
    #[cfg(not(unix))]
    let (dev, ino, ns) = (
        0,
        0,
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{dev}:{ino}:{}:{ns}", meta.len())
}

pub fn read(root: &Path, rel: &str) -> ApiResult<FileContent> {
    read_conditional(root, rel, None)
}

pub(crate) fn read_conditional(
    root: &Path,
    rel: &str,
    if_revision: Option<&str>,
) -> ApiResult<FileContent> {
    let path = resolve(root, Some(rel))?;
    if !std::fs::metadata(&path)
        .map_err(|e| ApiError::from_io(&e))?
        .is_file()
    {
        return Err(ApiError::bad_request("not a file"));
    }
    let mut file = std::fs::File::open(path).map_err(|e| ApiError::from_io(&e))?;
    let meta = file.metadata().map_err(|e| ApiError::from_io(&e))?;
    let token = revision(&meta);
    let not_modified = if_revision == Some(token.as_str());
    let size = meta.len();
    if !not_modified && size > READ_CAP {
        return Err(ApiError::bad_request(format!(
            "file is {size} bytes; the limit is {READ_CAP}"
        ))
        .with_data(serde_json::json!({ "size": size,"download":true })));
    }
    // Only sample the prefix on a hit. The adapter needs the file kind
    // even when neither text nor base64 is sent.
    let limit = if not_modified { 8192 } else { READ_CAP + 1 };
    let mut bytes = Vec::with_capacity(size.min(limit) as usize);
    (&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| ApiError::from_io(&e))?;
    if revision(&file.metadata().map_err(|e| ApiError::from_io(&e))?) != token {
        return Err(ApiError::bad_request("file changed during transfer"));
    }
    let mut content = FileContent {
        text: None,
        base64: None,
        size,
        binary: size > READ_CAP || bytes.iter().take(8192).any(|b| *b == 0),
        mtime: mtime_ms(&meta),
        revision: Some(token),
        not_modified,
    };
    if not_modified {
        // A sample can end inside a multibyte character.
        content.binary |=
            std::str::from_utf8(&bytes).is_err_and(|e| e.error_len().is_some() || size <= limit);
    } else if content.binary {
        content.base64 = Some(base64::engine::general_purpose::STANDARD.encode(bytes));
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => content.text = Some(text),
            Err(e) => {
                content.binary = true;
                content.base64 =
                    Some(base64::engine::general_purpose::STANDARD.encode(e.into_bytes()));
            }
        }
    }
    Ok(content)
}

/// Paths matching `query` as a fuzzy subsequence, best first. Respects
/// `.gitignore` and leaves out paths, with all they hold, that `skip` matches.
pub fn search(
    root: &Path,
    query: &str,
    limit: usize,
    suffix: bool,
    skip: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> ApiResult<Vec<String>> {
    let root = std::fs::canonicalize(root).map_err(|e| ApiError::from_io(&e))?;
    let query = if suffix {
        query
            .strip_prefix("./")
            .or_else(|| query.strip_prefix('/'))
            .unwrap_or(query)
    } else {
        query
    };
    // As in the TypeScript daemon, a link may differ in case from the file.
    let query = query.to_lowercase();
    let suffix_path = suffix.then(|| Path::new(&query));
    let query: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    let walker = ignore::WalkBuilder::new(&root)
        .hidden(false)
        .filter_entry(move |e| e.file_name() != ".git" && e.file_name() != ".jj" && !skip(e.path()))
        .build();
    let mut hits: Vec<(i64, String)> = vec![];
    for entry in walker.take(SEARCH_WALK_CAP).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = rel_of(&root, entry.path());
        if suffix_path.is_some_and(|q| !Path::new(&rel.to_lowercase()).ends_with(q)) {
            continue;
        }
        if let Some(score) = fuzzy_score(&query, &rel) {
            hits.push((score, rel));
        }
    }
    hits.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(&b.1))
    });
    Ok(hits.into_iter().take(limit).map(|(_, p)| p).collect())
}

/// Subsequence match with bonuses for consecutive characters, word starts and
/// matches in the file name. `None` when `query` is not a subsequence.
pub fn fuzzy_score(query: &[char], path: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = path.to_lowercase().chars().collect();
    let name_start = path
        .rfind('/')
        .map(|i| path[..=i].chars().count())
        .unwrap_or(0);
    let mut score = 0i64;
    let mut qi = 0;
    let mut prev: Option<usize> = None;
    for (i, &c) in hay.iter().enumerate() {
        if qi == query.len() {
            break;
        }
        if c != query[qi] {
            continue;
        }
        score += 1;
        if prev.is_some_and(|p| p + 1 == i) {
            score += 5;
        }
        if i == 0 || matches!(hay[i - 1], '/' | '-' | '_' | '.' | ' ') {
            score += 3;
        }
        if i >= name_start {
            score += 2;
        }
        prev = Some(i);
        qi += 1;
    }
    (qi == query.len()).then_some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_prefers_file_names_and_runs() {
        let q: Vec<char> = "main".chars().collect();
        let a = fuzzy_score(&q, "src/main.rs").unwrap_or(-1);
        let b = fuzzy_score(&q, "docs/m-a-i-n/readme.md").unwrap_or(-1);
        assert!(a > b, "{a} vs {b}");
        assert_eq!(fuzzy_score(&q, "src/lib.rs"), None);
    }

    #[test]
    fn resolve_rejects_escapes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("secret"), "x")?;
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link"))?;
        std::fs::write(dir.path().join("ok.txt"), "x")?;
        assert!(resolve(dir.path(), Some("ok.txt")).is_ok());
        for bad in ["../x", "link/secret", "/etc/passwd", "a/../../b"] {
            let err = resolve(dir.path(), Some(bad)).err().map(|e| e.code);
            assert_eq!(err.as_deref(), Some("forbidden"), "{bad}");
        }
        Ok(())
    }
}
