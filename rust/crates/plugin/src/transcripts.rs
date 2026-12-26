use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSession {
    pub session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub last_prompt: Option<String>,
    pub last_activity_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptItem {
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSubagent {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: SubagentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub trait Transcripts: Send + Sync {
    fn state_dir(&self, env: EnvLookup<'_>) -> Option<PathBuf>;

    fn list(&self, state_dir: &Path, cwd: &Path, limit: usize) -> Vec<TranscriptSession>;

    fn ran_in(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> bool;

    fn path(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Option<PathBuf>;

    fn items(&self, bytes: &[u8]) -> Vec<TranscriptItem>;

    fn discard(&self, state_dir: &Path, cwd: &Path, session_id: &str) {
        if let Some(path) = self.path(state_dir, cwd, session_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    fn discard_unused(&self, state_dir: &Path, cwd: &Path) {
        let _ = (state_dir, cwd);
    }

    fn session_loaded(&self, _state_dir: &Path, _cwd: &Path, _session_id: &str) {}

    fn subagents(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Vec<TranscriptSubagent> {
        let _ = (state_dir, cwd, session_id);
        Vec::new()
    }

    fn subagent_items(
        &self,
        state_dir: &Path,
        cwd: &Path,
        session_id: &str,
        id: &str,
    ) -> Option<Vec<(TranscriptItem, i64)>> {
        let _ = (state_dir, cwd, session_id, id);
        None
    }
}

pub fn parse_iso(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = s.get(19..)?;
    let mut ms = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        let head: String = frac[..digits]
            .chars()
            .chain("000".chars())
            .take(3)
            .collect();
        ms = head.parse::<i64>().ok()?;
        rest = &frac[digits..];
    }
    let offset = match rest.as_bytes().first() {
        None | Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            let o = (oh * 60 + om) * 60;
            if *sign == b'-' { -o } else { o }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    Some(secs * 1000 + ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
