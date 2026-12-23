//! Reads a session's transcripts when it is opened again (`loadPersistedHistory` in agent.ts
//! and `ClaudeWorker.start`).

use std::path::PathBuf;

use paseo_plugin::Transcripts;
use serde_json::Value;

use super::timeline::Timeline;
use super::turns::Out;
use super::{Inner, history, notification, now_ms};
use crate::sessions::ClaudeRecords;

/// Updates read ahead of the runtime. A transcript can hold far more than fits in memory twice.
const READ_AHEAD: usize = 64;

impl Inner {
    /// List the session's subagents and, when `conversation`, send what was said. A session
    /// without a transcript has no history; a transcript that cannot be read is an error.
    pub(super) async fn load_history(
        &self,
        cwd: &str,
        id: &str,
        conversation: bool,
    ) -> std::io::Result<()> {
        let env = self.launch.env.clone();
        let (cwd, id) = (PathBuf::from(cwd), id.to_string());
        let (tx, mut updates) = tokio::sync::mpsc::channel::<Value>(READ_AHEAD);
        let read = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let mut timeline = Timeline::default();
            timeline.set_home_from_env(&env);
            let var = |name: &str| env.get(name).cloned().or_else(|| std::env::var(name).ok());
            let Some(state) = crate::sessions::Claude.state_dir(&var) else {
                return Ok((history::Replay::default(), timeline));
            };
            let Some(found) = crate::subagents::claude_history(&state, &cwd, &id, now_ms())? else {
                return Ok((history::Replay::default(), timeline));
            };
            if conversation {
                let mut ids = notification::ReplayIds::default();
                for entry in ClaudeRecords::open(&found.transcript)? {
                    let mut entry = entry?;
                    if entry["isSidechain"] == true {
                        continue;
                    }
                    ids.assign(&mut entry);
                    for update in timeline.replay(&entry, &found.replay) {
                        // The session closed.
                        if tx.blocking_send(update).is_err() {
                            return Ok((found.replay, timeline));
                        }
                    }
                }
            }
            Ok((found.replay, timeline))
        });
        while let Some(update) = updates.recv().await {
            self.st().send(Out::Update(update));
            // Wait for it to go out, so the reader stays only `READ_AHEAD` ahead.
            self.flush().await;
        }
        let (replay, timeline) = read.await??;
        let mut st = self.st();
        st.children.restore(replay);
        st.timeline = timeline;
        Ok(())
    }
}
