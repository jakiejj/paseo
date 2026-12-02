//! Background tasks (V3 W6): what an agent's session left running outside
//! its turn, over Paseo's task extension ([`crate::acp::TASKS_METHOD`]).
//! An agent has the `background_tasks` capability when its adapter
//! advertised the extension in `initialize`; today that is the native Codex
//! adapter, whose tasks are Codex's background terminals.

use super::*;
use crate::acp::{TASK_NOT_FOUND, TASK_STOP_METHOD, TASKS_METHOD};

/// One background task.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundTask {
    /// The task id `agent.task.stop` takes (Codex: the terminal's process id).
    pub id: String,
    /// `shell` for a background terminal.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The OS process id, when the provider reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// `agent.tasks`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundTasks {
    pub tasks: Vec<BackgroundTask>,
}

impl AgentRt {
    /// The live session of an agent with the `background_tasks` capability;
    /// `None` when its adapter is not running (nothing can be left running).
    async fn task_session(&self) -> ApiResult<Option<Live>> {
        let st = self.st.lock().await;
        if !st
            .agent
            .capabilities
            .iter()
            .any(|c| c == "background_tasks")
        {
            return Err(ApiError::unsupported(format!(
                "provider {} does not report background tasks",
                st.agent.provider
            )));
        }
        Ok(st.live.clone().filter(|l| !l.conn.is_closed()))
    }

    /// The agent's background tasks.
    pub async fn tasks(&self) -> ApiResult<BackgroundTasks> {
        let Some(live) = self.task_session().await? else {
            return Ok(BackgroundTasks { tasks: vec![] });
        };
        let r = live
            .conn
            .request(TASKS_METHOD, json!({"sessionId": live.session_id}))
            .await
            .map_err(internal)?;
        let tasks = serde_json::from_value(r["tasks"].clone()).map_err(internal)?;
        Ok(BackgroundTasks { tasks })
    }

    /// Stop background task `task`, or every one when `None`.
    pub async fn stop_task(&self, task: Option<&str>) -> ApiResult<()> {
        let ids = match task {
            Some(t) => vec![t.to_string()],
            None => self
                .tasks()
                .await?
                .tasks
                .into_iter()
                .map(|t| t.id)
                .collect(),
        };
        let Some(live) = self.task_session().await? else {
            return match task {
                Some(t) => Err(ApiError::not_found(format!("no background task {t}"))),
                None => Ok(()),
            };
        };
        for id in ids {
            let r = live
                .conn
                .request(
                    TASK_STOP_METHOD,
                    json!({"sessionId": live.session_id, "taskId": id}),
                )
                .await;
            match r {
                Ok(_) => {}
                // Stopping all: one that ended meanwhile is fine.
                Err(e) if e.code == TASK_NOT_FOUND && task.is_none() => {}
                Err(e) if e.code == TASK_NOT_FOUND => {
                    return Err(ApiError::not_found(format!("no background task {id}")));
                }
                Err(e) => return Err(internal(e)),
            }
        }
        Ok(())
    }
}
