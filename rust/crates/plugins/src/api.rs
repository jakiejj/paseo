//! `plugin.*` and `usage.*` methods and the `usage.report` topic.

use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::agent_api::AgentApi;
use paseo_core::protocol::CollectionDelta;
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, Done, Empty, MethodOpts, Registry, SubEvent, Subscription,
    broadcast_events, internal,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::registry::{PluginEntry, Plugins};
use crate::usage::{ListOptions, ReportEntry, UsageEngine};

pub const USAGE_TOPIC: &str = "usage.report";
/// The event `usage.list` sends per report: `{id, event: "usage.report", data: <report>}`.
pub const USAGE_EVENT: &str = "usage.report";
/// Host capability clients check before using `usage.*`.
pub const USAGE_CAPABILITY: &str = "usage";
pub const NATIVE_PLUGIN_MANAGEMENT_CAPABILITY: &str = "native_plugin_management";
const LOG_TAIL_MAX: usize = 2000;

#[derive(Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct ReloadParams {
    /// Restart only this external plugin; all of them when absent.
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct LogsParams {
    id: String,
    /// Lines from the end, default 200, at most 2000.
    #[serde(default)]
    tail: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
struct PluginList {
    plugins: Vec<PluginEntry>,
}

#[derive(Serialize, JsonSchema)]
struct LogLines {
    lines: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct UsageListParams {
    /// Skip the 5-minute cache.
    #[serde(default)]
    force: bool,
    /// Only these report ids (from an earlier listing); nothing is discovered.
    #[serde(default)]
    ids: Option<Vec<String>>,
    /// Only the accounts this agent's session uses.
    #[serde(default)]
    agent_id: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct UsageList {
    reports: Vec<ReportEntry>,
}

/// Tell the agent runtime, in this process or the agent session holder, to read the plugin
/// settings again, so the providers it launches follow them.
async fn runtime_reads_settings(ctx: &Ctx) -> ApiResult<()> {
    ctx.provider_plugins_reload(&Caller::Internal).await
}

pub fn register(reg: &mut Registry, plugins: Arc<Plugins>, engine: Arc<UsageEngine>) {
    reg.capability(USAGE_CAPABILITY);
    reg.capability(NATIVE_PLUGIN_MANAGEMENT_CAPABILITY);
    let p = plugins.clone();
    reg.method(
        "plugin.list",
        MethodOpts::client("Built-in and external plugins with their state and contributions")
            .permission(Permission::DaemonManage),
        move |_req, _: Empty| {
            let p = p.clone();
            async move {
                ApiResult::Ok(PluginList {
                    plugins: p.list().await,
                })
            }
        },
    );
    for (name, on, doc) in [
        (
            "plugin.enable",
            true,
            "Turn a plugin on (saved in the daemon's db)",
        ),
        (
            "plugin.disable",
            false,
            "Turn a plugin off and stop its process (saved in the daemon's db)",
        ),
    ] {
        let p = plugins.clone();
        reg.method(
            name,
            MethodOpts::client(doc).permission(Permission::DaemonManage),
            move |req, a: IdParams| {
                let p = p.clone();
                async move {
                    p.set_enabled(&a.id, on).await?;
                    runtime_reads_settings(&req.ctx).await?;
                    ApiResult::Ok(Done::ok())
                }
            },
        );
    }
    let p = plugins.clone();
    reg.method(
        "plugin.reload",
        MethodOpts::client("Re-read [plugins] from config.toml and restart external plugins")
            .permission(Permission::DaemonManage),
        move |req, a: ReloadParams| {
            let p = p.clone();
            async move {
                p.reload(a.id.as_deref()).await?;
                runtime_reads_settings(&req.ctx).await?;
                ApiResult::Ok(PluginList {
                    plugins: p.list().await,
                })
            }
        },
    );
    let p = plugins.clone();
    reg.method(
        "plugin.logs",
        MethodOpts::client("The end of an external plugin's stderr log")
            .permission(Permission::DaemonManage),
        move |_req, a: LogsParams| {
            let p = p.clone();
            async move {
                let tail = a.tail.unwrap_or(200).min(LOG_TAIL_MAX);
                ApiResult::Ok(LogLines {
                    lines: p.logs(&a.id, tail)?,
                })
            }
        },
    );

    let e = engine.clone();
    reg.method(
        "usage.list",
        MethodOpts::client(
            "Usage reports. Each one is first sent as a call event {id, event:\"usage.report\", data} as soon as it is ready",
        ).permission(Permission::DaemonRead),
        move |req, a: UsageListParams| {
            let e = e.clone();
            async move {
                if a.agent_id.is_some() && a.ids.is_some() {
                    return Err(ApiError::bad_request("agent_id and ids cannot be combined"));
                }
                // Each report goes out as a call event as soon as it is ready; all of them
                // before the reply.
                let (tx, mut rx) = mpsc::unbounded_channel();
                let list = e.list(
                    &req.ctx,
                    ListOptions {
                        force: a.force,
                        ids: a.ids,
                        agent_id: a.agent_id,
                        reports: Some(tx),
                    },
                );
                let forward = async {
                    while let Some(entry) = rx.recv().await {
                        match serde_json::to_value(&entry) {
                            Ok(data) => req.emit(USAGE_EVENT, data).await,
                            Err(err) => tracing::warn!("usage report: {err}"),
                        }
                    }
                };
                let (reports, ()) = tokio::join!(list, forward);
                ApiResult::Ok(UsageList { reports: reports? })
            }
        },
    );
    reg.topic::<Empty, _, _>(
        USAGE_TOPIC,
        MethodOpts::client(
            "Usage reports: snapshot = cached reports, delta = {op:\"upsert\", item: report} for every report usage.list produces",
        ).permission(Permission::DaemonRead),
        move |_req| {
            let e = engine.clone();
            async move {
                let (seq, cached, rx) = e.subscribe();
                Ok(Subscription {
                    snapshot: Some(serde_json::to_value(cached).map_err(internal)?),
                    seq,
                    binary: false,
                    watch: None,
                    events: broadcast_events(rx, |(seq, entry)| {
                        CollectionDelta::upsert(&entry)
                            .ok()
                            .map(|delta| SubEvent::Delta { seq, delta })
                    }),
                })
            }
        },
    );
}
