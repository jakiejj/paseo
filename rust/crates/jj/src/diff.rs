use std::path::Path;

use crate::model::DiffFile;
use crate::runner::{ApiResult, Jj, Lane};
use crate::template::{DIFF_ENTRY, parse_diff_entries};

pub const MAX_PATCH_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_DIFF_FILES: usize = 1000;
pub const MAX_DIFF_PATCH_BYTES: usize = 32 * 1024 * 1024;
pub const PATCH_HEAD_BYTES: usize = 4096;

#[derive(Debug, Default)]
pub struct PatchChunk {
    buf: Vec<u8>,
    pub dropped: bool,
    pub additions: u32,
    pub deletions: u32,
    in_hunk: bool,
}

impl PatchChunk {
    fn head(&self) -> String {
        let head = &self.buf[..self.buf.len().min(PATCH_HEAD_BYTES)];
        String::from_utf8_lossy(head).into_owned()
    }

    pub fn status(&self) -> &'static str {
        patch_status(&self.head())
    }

    pub fn binary(&self) -> bool {
        self.head()
            .lines()
            .take_while(|l| !l.starts_with("@@"))
            .any(|l| l.starts_with("Binary files ") || l == "GIT binary patch")
    }

    pub fn into_text(self) -> String {
        if self.dropped {
            String::new()
        } else {
            String::from_utf8(self.buf)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        }
    }

    fn line_start(&mut self, b: u8) {
        match b {
            b'@' => self.in_hunk = true,
            b'+' if self.in_hunk => self.additions += 1,
            b'-' if self.in_hunk => self.deletions += 1,
            _ => {}
        }
    }
}

pub struct PatchSplitter {
    per_file: usize,
    total: usize,
    max_files: usize,
    kept: usize,
    chunks: Vec<PatchChunk>,
    head: Vec<u8>,
    at_line_start: bool,
    full: bool,
}

const DIFF_HEADER: &[u8] = b"diff --git ";

impl PatchSplitter {
    pub fn new(per_file: usize, total: usize, max_files: usize) -> Self {
        Self {
            per_file,
            total,
            max_files,
            kept: 0,
            chunks: vec![],
            head: vec![],
            at_line_start: true,
            full: false,
        }
    }

    pub fn feed(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            if self.full {
                return false;
            }
            if self.at_line_start {
                let b = data[0];
                data = &data[1..];
                if self.head.is_empty()
                    && let Some(c) = self.chunks.last_mut()
                {
                    c.line_start(b);
                }
                self.head.push(b);
                if DIFF_HEADER.starts_with(&self.head) {
                    if self.head.len() == DIFF_HEADER.len() {
                        if self.chunks.len() >= self.max_files {
                            self.full = true;
                            return false;
                        }
                        self.chunks.push(PatchChunk::default());
                        self.flush_head();
                    }
                } else {
                    self.flush_head();
                    self.at_line_start = b == b'\n';
                }
                continue;
            }
            let end = data
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |i| i + 1);
            self.append(&data[..end]);
            self.at_line_start = data[end - 1] == b'\n';
            data = &data[end..];
        }
        true
    }

    pub fn finish(mut self) -> Vec<PatchChunk> {
        self.flush_head();
        self.chunks
    }

    fn flush_head(&mut self) {
        let head = std::mem::take(&mut self.head);
        self.append(&head);
        self.at_line_start = false;
    }

    fn append(&mut self, bytes: &[u8]) {
        let Some(c) = self.chunks.last_mut() else {
            return;
        };
        if !c.dropped
            && (c.buf.len() + bytes.len() > self.per_file || self.kept + bytes.len() > self.total)
        {
            c.dropped = true;
            let keep = c.buf.len().min(PATCH_HEAD_BYTES);
            self.kept -= c.buf.len() - keep;
            c.buf.truncate(keep);
            c.buf.shrink_to_fit();
        }
        let take = if c.dropped {
            bytes
                .len()
                .min(PATCH_HEAD_BYTES.saturating_sub(c.buf.len()))
        } else {
            bytes.len()
        };
        c.buf.extend_from_slice(&bytes[..take]);
        self.kept += take;
    }
}

pub fn split_patch(patch: &str) -> Vec<String> {
    let mut chunks: Vec<String> = vec![];
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") || chunks.is_empty() {
            chunks.push(String::new());
        }
        if let Some(c) = chunks.last_mut() {
            c.push_str(line);
        }
    }
    chunks.retain(|c| c.starts_with("diff --git "));
    chunks
}

pub fn patch_status(chunk: &str) -> &'static str {
    for line in chunk.lines().take_while(|l| !l.starts_with("@@")) {
        if line.starts_with("new file mode") {
            return "added";
        }
        if line.starts_with("deleted file mode") {
            return "deleted";
        }
        if line.starts_with("rename from") {
            return "renamed";
        }
    }
    "modified"
}

#[derive(Debug, Clone, Copy)]
pub enum DiffRange<'a> {
    Revisions(&'a str),
    FromTo { from: &'a str, to: &'a str },
}

impl DiffRange<'_> {
    fn args(&self) -> Vec<String> {
        match self {
            DiffRange::Revisions(r) => vec![format!("--revisions={r}")],
            DiffRange::FromTo { from, to } => vec![format!("--from={from}"), format!("--to={to}")],
        }
    }
}

pub fn path_fileset(path: &str) -> String {
    format!(
        "root:\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

pub async fn diff(
    jj: &Jj,
    root: &Path,
    range: DiffRange<'_>,
    paths: &[&str],
) -> ApiResult<Vec<DiffFile>> {
    let mut tail: Vec<String> = vec!["--".into()];
    tail.extend(paths.iter().map(|p| path_fileset(p)));

    let mut entry_args: Vec<String> = vec!["diff".into(), "--template".into(), DIFF_ENTRY.into()];
    entry_args.extend(range.args());
    entry_args.extend(tail.iter().cloned());
    let mut patch_args: Vec<String> = vec!["diff".into(), "--git".into()];
    patch_args.extend(range.args());
    patch_args.extend(tail);

    let cmd = jj.read(root).lane(Lane::High);
    let mut splitter = PatchSplitter::new(MAX_PATCH_BYTES, MAX_DIFF_PATCH_BYTES, MAX_DIFF_FILES);
    let (entries, ()) = tokio::try_join!(
        cmd.run(&entry_args),
        cmd.stream(&patch_args, |b| splitter.feed(b))
    )?;
    let mut entries = parse_diff_entries(&entries)?;
    entries.truncate(MAX_DIFF_FILES);
    let chunks = splitter.finish();
    let aligned = chunks.len() == entries.len();
    let mut chunks = chunks.into_iter();
    Ok(entries
        .into_iter()
        .map(|e| {
            let chunk = if aligned {
                chunks.next().unwrap_or_default()
            } else {
                PatchChunk {
                    dropped: true,
                    ..PatchChunk::default()
                }
            };
            DiffFile {
                path: e.path,
                old_path: e.old_path,
                status: e.status,
                binary: chunk.binary(),
                additions: chunk.additions,
                deletions: chunk.deletions,
                conflicted: e.conflicted,
                truncated: chunk.dropped,
                patch: chunk.into_text(),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lines_and_spots_binary_files_while_streaming() {
        let p = "diff --git a/a.txt b/a.txt\nindex f0f2307464..08ddedb176 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,4 @@ l1\n l1\n-l2\n+L2\n l3\n+l4\n\
diff --git a/bin.dat b/bin.dat\nindex 8352675d67..a903574af0 100644\nBinary files a/bin.dat and b/bin.dat differ\n\
diff --git a/old.txt b/new.txt\nrename from old.txt\nrename to new.txt\n\
diff --git a/d.txt b/d.txt\ndeleted file mode 100644\n--- a/d.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n--- not a header\n-+x\n";
        for piece in [1, 2, 5, 64, 4096] {
            let c = split_streamed(p, piece, (usize::MAX, usize::MAX, usize::MAX));
            let got: Vec<(&str, bool, u32, u32)> = c
                .iter()
                .map(|c| (c.status(), c.binary(), c.additions, c.deletions))
                .collect();
            assert_eq!(
                got,
                vec![
                    ("modified", false, 2, 1),
                    ("modified", true, 0, 0),
                    ("renamed", false, 0, 0),
                    ("deleted", false, 0, 2),
                ],
                "{piece}"
            );
        }
        let c = split_streamed(p, 7, (40, usize::MAX, usize::MAX));
        assert!(c[0].dropped);
        assert_eq!((c[0].additions, c[0].deletions), (2, 1));
    }

    #[test]
    fn splits_patches() {
        let p = "diff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+hi\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b\n";
        let c = split_patch(p);
        assert_eq!(c.len(), 2);
        assert_eq!(patch_status(&c[0]), "added");
        assert_eq!(patch_status(&c[1]), "modified");
    }

    fn split_streamed(p: &str, piece: usize, caps: (usize, usize, usize)) -> Vec<PatchChunk> {
        let mut s = PatchSplitter::new(caps.0, caps.1, caps.2);
        for part in p.as_bytes().chunks(piece) {
            if !s.feed(part) {
                break;
            }
        }
        s.finish()
    }

    #[test]
    fn streamed_patches_split_like_whole_ones_and_stay_within_caps() {
        let p = "preamble\ndiff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+diff --git x\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b";
        let whole = split_patch(p);
        for piece in [1, 3, 11, 12, 1000] {
            let c = split_streamed(p, piece, (usize::MAX, usize::MAX, usize::MAX));
            assert_eq!(c.len(), 2, "{piece}");
            assert_eq!(c[0].status(), "added");
            assert_eq!(c[1].status(), "modified");
            let texts: Vec<String> = c.into_iter().map(PatchChunk::into_text).collect();
            assert_eq!(texts, whole, "{piece}");
        }

        let big = format!(
            "diff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+{}\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b\n",
            "z".repeat(PATCH_HEAD_BYTES * 4)
        );
        let mut s = PatchSplitter::new(1000, usize::MAX, usize::MAX);
        assert!(s.feed(big.as_bytes()));
        assert!(s.kept <= PATCH_HEAD_BYTES + 100, "{}", s.kept);
        let c = s.finish();
        assert!(c[0].dropped && c[0].status() == "added");
        assert!(!c[1].dropped);
        let c = split_streamed(&big, 7, (usize::MAX, PATCH_HEAD_BYTES * 4 + 60, usize::MAX));
        assert!(!c[0].dropped && c[1].dropped);
        let mut s = PatchSplitter::new(usize::MAX, usize::MAX, 1);
        assert!(!s.feed(big.as_bytes()));
        assert_eq!(s.finish().len(), 1);
    }
}
