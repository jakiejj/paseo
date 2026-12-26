use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use paseo_core::Permission;
use paseo_core::auth::LINK_TOKEN_PREFIX;
use paseo_core::ids::{new_id, now_ms, secret};
use paseo_core::{ApiError, ApiResult, Caller, Done, Empty, MethodOpts, Registry, internal};
use paseo_protocol::code;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::code::{JoinCode, accept_url, advertised, ws_url};
use crate::runtime::{
    ACCOUNTS_CAPABILITY, Cluster, HostStatus, LinkReport, REVERSE_CAPABILITY, dial,
    for_older_build, is_owner,
};
use crate::state::{ClusterCmd, ClusterState, Entry, LinkInfo, MemberInfo, link_key};

pub const ACCEPT_PATH: &str = "/cluster/accept";
pub const REMOVED_PATH: &str = "/cluster/removed";

#[derive(Serialize, Deserialize)]
pub struct RemovedParams {
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub struct RemovedResult {
    pub removed: bool,
}

#[derive(Deserialize, JsonSchema)]
struct CreateParams {
    name: String,
    /// Address other members dial to reach this host (`host:port` or `ws://…`),
    /// or `none` when they cannot. Defaults to `[cluster] address`, then the
    /// listen address.
    #[serde(default)]
    address: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClusterInfo {
    pub id: String,
    pub name: String,
    /// Secret ntfy topic every host posts notifications to.
    pub ntfy_topic: String,
    pub members: Vec<MemberInfo>,
    pub links: Vec<LinkInfo>,
}

#[derive(Serialize, JsonSchema)]
struct InviteResult {
    /// One-time join code for `cluster.join`.
    code: String,
}

#[derive(Deserialize, JsonSchema)]
struct JoinParams {
    code: String,
    /// Member to join through; defaults to the address inside the code.
    #[serde(default)]
    address: Option<String>,
    /// This host's own address for the others to dial, or `none`. Defaults like `cluster.create`.
    #[serde(default)]
    self_address: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct LinkParams {
    /// Address of another member of this cluster.
    address: String,
}

#[derive(Deserialize, JsonSchema)]
struct UnlinkParams {
    /// One end of the link.
    host: String,
    /// The other end; defaults to this host.
    #[serde(default)]
    peer: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct RemoveHostParams {
    host: String,
}

#[derive(Deserialize, JsonSchema)]
struct RenameParams {
    name: String,
}

#[derive(Serialize, JsonSchema)]
struct RenameResult {
    name: String,
}

fn clean_host_name(raw: &str) -> ApiResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "a host name is 1–64 characters with no control characters",
        ));
    }
    Ok(name.to_string())
}

#[derive(Deserialize, JsonSchema)]
struct LeaveParams {
    /// Reset even when no member could be told that this host is leaving.
    #[serde(default)]
    force: bool,
}

#[derive(Serialize, Deserialize)]
struct AcceptParams {
    secret: String,
    host_id: String,
    name: String,
    #[serde(default)]
    address: Option<String>,
    version: String,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    accounts: bool,
}

#[derive(Serialize, Deserialize)]
struct AcceptResult {
    host: String,
    token: String,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct SyncParams {
    entries: Vec<Entry>,
    /// Ask for the receiver's full record back (anti-entropy on connect).
    #[serde(default)]
    full: bool,
    /// The sender's cluster capabilities ([`ACCOUNTS_CAPABILITY`]); absent
    /// from older builds. Without it, the full record comes back without
    /// what an older build must not get ([`for_older_build`]).
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema, Default)]
struct SyncResult {
    #[serde(default)]
    entries: Vec<Entry>,
    /// The receiver's cluster capabilities, as in [`SyncParams`].
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct LinkStateParams {
    reports: Vec<LinkReport>,
    /// Ask for every report the receiver knows back (on link up).
    #[serde(default)]
    full: bool,
}

#[derive(Serialize, JsonSchema)]
struct LinkStateResult {
    reports: Vec<LinkReport>,
}

#[derive(Deserialize, JsonSchema)]
struct ForwardParams {
    target: String,
    #[serde(default)]
    dispatch: Option<String>,
    #[schemars(with = "Value")]
    caller: Caller,
    method: String,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    hops: u32,
    /// Who sent the call at the entry host ([`paseo_core::origin`]); absent from older hosts.
    #[serde(default)]
    #[schemars(with = "Option<Value>")]
    origin: Option<paseo_core::origin::MessageOrigin>,
}

#[derive(Deserialize, JsonSchema)]
struct ForwardSubParams {
    target: String,
    #[schemars(with = "Value")]
    caller: Caller,
    topic: String,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    hops: u32,
}

fn info(state: &ClusterState) -> ApiResult<ClusterInfo> {
    let c = state
        .cluster()
        .ok_or_else(|| ApiError::not_found("this host is not in a cluster"))?;
    Ok(ClusterInfo {
        id: c.id,
        name: c.name,
        ntfy_topic: c.ntfy_topic,
        members: state.members(),
        links: state.links(),
    })
}

async fn removal_arrives(c: &Cluster) -> bool {
    let me = c.me().to_string();
    let mut rx = c.log.watch();
    let removed = rx.wait_for(|s| !s.is_live_member(&me));
    matches!(
        tokio::time::timeout(Duration::from_secs(5), removed).await,
        Ok(Ok(_))
    )
}

fn link_peer(c: &Cluster, caller: &Caller) -> ApiResult<String> {
    let Caller::Peer { host } = caller else {
        return Err(ApiError::forbidden("only cluster links may call this"));
    };
    if !c.log.state().is_live_member(host) {
        return Err(ApiError::forbidden(format!(
            "{host} is not a member of this cluster"
        )));
    }
    Ok(host.clone())
}

fn check_origin(c: &Cluster, peer: &str, caller: &Caller, hops: u32) -> ApiResult<()> {
    let host = match caller {
        Caller::Agent { host, .. } | Caller::Peer { host } => host,
        Caller::Client { .. } | Caller::Internal => return Ok(()),
    };
    if host == c.me() {
        return Err(ApiError::forbidden(format!(
            "a link may not speak for this host's own {} callers",
            caller.kind()
        )));
    }
    if hops <= 1 && host != peer {
        return Err(ApiError::forbidden(format!(
            "{peer} forwarded a call naming host {host} as its origin"
        )));
    }
    Ok(())
}

fn valid_host_id(id: &str) -> bool {
    id.strip_prefix("hst_").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn already_in_cluster(id: &str) -> ApiError {
    ApiError::conflict(format!(
        "this host already belongs to cluster {id}; run cluster.leave first"
    ))
}

async fn accept(c: &Cluster, p: AcceptParams) -> ApiResult<AcceptResult> {
    let Some(retry) = c.invite_status(&p.secret, &p.host_id).await? else {
        return Err(ApiError::forbidden("invalid, expired or used invite"));
    };
    if !valid_host_id(&p.host_id) {
        return Err(ApiError::bad_request(format!(
            "host id {:?} is not hst_ and 16 lowercase hex digits",
            p.host_id
        )));
    }
    if p.version != c.ctx.version {
        tracing::info!(
            host = p.host_id,
            version = p.version,
            "admitting a host on another version"
        );
    }
    let state = c.log.state();
    if state.cluster().is_none() {
        return Err(ApiError::not_found("this host is not in a cluster"));
    }
    if p.host_id == c.me() {
        return Err(ApiError::conflict(format!(
            "host id {:?} is this host's own id",
            p.host_id
        )));
    }
    if let Some(address) = &p.address
        && crate::code::is_listen_address(address, c.ctx.config.server.listen.primary())
    {
        return Err(ApiError::bad_request(format!(
            "address {address} is this host's own listener; it cannot be a member's address"
        )));
    }
    let joiner_has_accounts = p.capabilities.iter().any(|c| c == ACCOUNTS_CAPABILITY);
    let record_has_accounts = !state.accounts().is_empty()
        || state
            .tokens()
            .values()
            .any(|t| t.revoked_at.is_none() && !is_owner(t.account_id.as_deref()));
    if record_has_accounts && !joiner_has_accounts {
        return Err(ApiError::conflict(format!(
            "host {} runs a build that cannot replicate accounts, and this cluster has accounts \
             besides the owner; update it before it joins",
            p.name
        )));
    }
    if p.accounts
        && let Err(why) = c.check_accounts_capable()
    {
        return Err(ApiError::conflict(format!(
            "host {} has accounts besides the owner, and {why}",
            p.name
        )));
    }
    let member = state.member(&p.host_id);
    if let Some(m) = &member
        && (m.removed || !retry)
    {
        return Err(ApiError::conflict(if m.removed {
            format!(
                "host {} was removed from this cluster and cannot rejoin",
                p.host_id
            )
        } else {
            format!("host {} is already a member of this cluster", p.host_id)
        }));
    }
    if !c.spend_invite(&p.secret, &p.host_id).await? {
        return Err(ApiError::forbidden("invalid, expired or used invite"));
    }
    let link_name = format!("{LINK_TOKEN_PREFIX}{}", p.host_id);
    c.ctx.auth.revoke(&link_name).await.map_err(internal)?;
    let now = now_ms();
    let mut cmds: Vec<ClusterCmd> = state
        .tokens()
        .into_values()
        .filter(|t| t.revoked_at.is_none() && t.name == link_name)
        .map(|mut t| {
            t.revoked_at = Some(now);
            ClusterCmd::PutToken(t)
        })
        .collect();
    let (_, token) = c.ctx.auth.issue_link(&p.host_id).await.map_err(internal)?;
    if member.is_none() {
        cmds.push(ClusterCmd::AddMember {
            host_id: p.host_id.clone(),
            name: state.unique_member_name(&p.name),
            address: p.address.map(|a| ws_url(&a)),
        });
        cmds.push(ClusterCmd::AddLink {
            dial_address: None,
            a: c.me().into(),
            b: p.host_id,
        });
    }
    if !cmds.is_empty() {
        c.log.propose_all(cmds).await?;
    }
    if let Err(e) = c.sync_tokens().await {
        tracing::warn!("token sync after accept: {e}");
    }
    Ok(AcceptResult {
        host: c.me().into(),
        token,
        entries: c
            .log
            .state()
            .entries()
            .filter(|e| joiner_has_accounts || for_older_build(e))
            .cloned()
            .collect(),
    })
}

fn status_of(e: &ApiError) -> StatusCode {
    match e.code.as_str() {
        "forbidden" => StatusCode::FORBIDDEN,
        "not_found" => StatusCode::NOT_FOUND,
        "bad_request" => StatusCode::BAD_REQUEST,
        "conflict" | code::VERSION_MISMATCH => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn accept_http(State(c): State<Arc<Cluster>>, Json(p): Json<AcceptParams>) -> Response {
    match accept(&c, p).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => (status_of(&e), Json(e)).into_response(),
    }
}

async fn removed_http(State(c): State<Arc<Cluster>>, Json(p): Json<RemovedParams>) -> Response {
    Json(RemovedResult {
        removed: c.is_removed_link(&p.token),
    })
    .into_response()
}

async fn post_accept(
    home: &std::path::Path,
    address: &str,
    p: &AcceptParams,
) -> ApiResult<AcceptResult> {
    if crate::et::is_et(address) {
        let body = serde_json::to_vec(p).map_err(internal)?;
        let (status, body) =
            crate::et::post_json(home, address, ACCEPT_PATH, &body, Duration::from_secs(60))
                .await
                .map_err(|e| ApiError::unavailable(format!("connect {address}: {e:#}")))?;
        if (200..300).contains(&status) {
            return serde_json::from_slice(&body).map_err(internal);
        }
        return Err(serde_json::from_slice::<ApiError>(&body)
            .unwrap_or_else(|_| ApiError::unavailable(format!("{address}: HTTP {status}"))));
    }
    let url = accept_url(address);
    let res = reqwest::Client::new()
        .post(&url)
        .timeout(Duration::from_secs(30))
        .json(p)
        .send()
        .await
        .map_err(|e| ApiError::unavailable(format!("connect {url}: {e}")))?;
    let ok = res.status().is_success();
    let body = res
        .bytes()
        .await
        .map_err(|e| ApiError::unavailable(format!("read {url}: {e}")))?;
    if ok {
        return serde_json::from_slice(&body).map_err(internal);
    }
    Err(
        serde_json::from_slice::<ApiError>(&body).unwrap_or_else(|_| {
            ApiError::unavailable(format!(
                "{url}: {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ))
        }),
    )
}

pub fn register(c: &Arc<Cluster>, reg: &mut Registry) {
    let cl = c.clone();
    reg.method(
        "cluster.agent_callback",
        MethodOpts::internal("Complete an in-flight agent seed or handoff"),
        move |req, p: crate::dispatch::Callback| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                c.dispatch.complete(&c, &peer, p).await
            }
        },
    );
    reg.http(
        axum::Router::new()
            .route(ACCEPT_PATH, post(accept_http))
            .route(REMOVED_PATH, post(removed_http))
            .with_state(c.clone()),
    );

    reg.method(
        "et.session.create",
        MethodOpts::client(
            "Credential for one Eternal Terminal session on this host's embedded ET server",
        )
        .permission(Permission::WorkspaceWrite),
        |req, _: Empty| async move { et_session_create(&req.ctx, &req.caller) },
    );

    let cl = c.clone();
    reg.method(
        "cluster.create",
        MethodOpts::client("Create a cluster; this host becomes its first member")
            .permission(Permission::TunnelManage),
        move |_req, p: CreateParams| {
            let c = cl.clone();
            async move {
                if let Some(cur) = c.log.state().cluster() {
                    return Err(already_in_cluster(&cur.id));
                }
                let address = advertised(p.address.as_deref(), c.default_address.clone());
                c.sweep_link_tokens().await?;
                c.mint_link_token().await?;
                c.log
                    .propose_all(vec![
                        ClusterCmd::Create {
                            id: new_id("cls"),
                            name: p.name,
                            ntfy_topic: secret(16),
                        },
                        ClusterCmd::AddMember {
                            host_id: c.me().into(),
                            name: c.my_name(),
                            address,
                        },
                    ])
                    .await?;
                if let Err(e) = c.sync_tokens().await {
                    tracing::warn!("token sync after create: {e}");
                }
                info(&c.log.state())
            }
        },
    );

    let cl = c.clone();
    reg.method("cluster.invite", MethodOpts::client("One-time code another host uses with cluster.join").permission(Permission::TunnelManage), move |_req, _: Empty| {
        let c = cl.clone();
        async move {
            let state = c.log.state();
            let cluster = state.cluster().ok_or_else(|| ApiError::not_found("this host is not in a cluster"))?;
            if !state.is_live_member(c.me()) {
                return Err(ApiError::conflict("this host was removed from the cluster"));
            }
            let address = state.member(c.me()).and_then(|m| m.address).ok_or_else(|| {
                ApiError::bad_request("this host has no address; set [cluster] address or pass address to cluster.create")
            })?;
            let secret = c.new_invite().await?;
            Ok(InviteResult { code: JoinCode { cluster: cluster.id, address, secret }.encode() })
        }
    });

    let cl = c.clone();
    reg.method(
        "cluster.join",
        MethodOpts::client("Join a cluster through a member, creating one link")
            .permission(Permission::TunnelManage),
        move |_req, p: JoinParams| {
            let c = cl.clone();
            async move {
                if let Some(cur) = c.log.state().cluster() {
                    return Err(already_in_cluster(&cur.id));
                }
                let code = JoinCode::decode(&p.code)
                    .ok_or_else(|| ApiError::bad_request("invalid join code"))?;
                let address = ws_url(p.address.as_deref().unwrap_or(&code.address));
                let accept = AcceptParams {
                    secret: code.secret.clone(),
                    host_id: c.me().into(),
                    name: c.my_name(),
                    address: advertised(p.self_address.as_deref(), c.default_address.clone()),
                    version: c.ctx.version.clone(),
                    capabilities: vec![ACCOUNTS_CAPABILITY.into()],
                    accounts: c.ctx.auth.has_other_accounts().await.map_err(internal)?,
                };
                let res = post_accept(&c.ctx.config.home, &address, &accept).await?;
                let mut incoming = ClusterState::default();
                for e in &res.entries {
                    incoming.merge(e.clone());
                }
                if incoming.cluster().map(|x| x.id) != Some(code.cluster.clone()) {
                    return Err(ApiError::conflict(format!(
                        "{address} is not a member of cluster {}",
                        code.cluster
                    )));
                }
                c.set_link_secret(res.token).await?;
                c.log
                    .merge_remote(res.entries, Some(res.host))
                    .await
                    .map_err(internal)?;
                if let Err(e) = c.sync_tokens().await {
                    tracing::warn!("token sync after join: {e}");
                }
                info(&c.log.state())
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.link",
        MethodOpts::client("Add a link from this host to another member")
            .permission(Permission::TunnelManage),
        move |_req, p: LinkParams| {
            let c = cl.clone();
            async move {
                let state = c.log.state();
                info(&state)?;
                let secret = c
                    .link_secret()
                    .ok_or_else(|| ApiError::internal("this host has no link token"))?;
                let address = ws_url(&p.address);
                let client = dial(&c.ctx.config.home, &address, &secret).await?;
                let peer = client.welcome.host.clone();
                if peer == c.me() {
                    return Err(ApiError::bad_request("that address is this host"));
                }
                if !state.is_live_member(&peer) {
                    return Err(ApiError::bad_request(format!(
                        "host {peer} is not a member of this cluster"
                    )));
                }
                let key = link_key(c.me(), &peer);
                c.log
                    .propose(ClusterCmd::AddLink {
                        dial_address: Some(address),
                        a: c.me().into(),
                        b: peer.clone(),
                    })
                    .await?;
                let state = c.log.state();
                if state.get(&key).is_some_and(|e| e.removed) {
                    return Err(ApiError::conflict(format!(
                        "a newer unlink of {peer} won; check the clocks and retry"
                    )));
                }
                info(&state)
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.unlink",
        MethodOpts::client("Remove a link; cluster.link can add it again")
            .permission(Permission::TunnelManage),
        move |_req, p: UnlinkParams| {
            let c = cl.clone();
            async move {
                let state = c.log.state();
                info(&state)?;
                let a = p
                    .peer
                    .map_or_else(|| c.me().into(), |h| c.resolve(&state, &h));
                let b = c.resolve(&state, &p.host);
                if !state
                    .links()
                    .iter()
                    .any(|l| (l.a == a && l.b == b) || (l.a == b && l.b == a))
                {
                    return Err(ApiError::not_found(format!("no link between {a} and {b}")));
                }
                c.log.propose(ClusterCmd::RemoveLink { a, b }).await?;
                info(&c.log.state())
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.remove_host",
        MethodOpts::client("Remove a member for good; it cannot rejoin with the same host id")
            .permission(Permission::TunnelManage),
        move |_req, mut p: RemoveHostParams| {
            let c = cl.clone();
            async move {
                let state = c.log.state();
                info(&state)?;
                p.host = c.resolve(&state, &p.host);
                if p.host == c.me() {
                    return Err(ApiError::bad_request(
                        "remove this host from another member",
                    ));
                }
                if state.member(&p.host).is_none() {
                    return Err(ApiError::not_found(format!("no member {}", p.host)));
                }
                let mut cmds: Vec<ClusterCmd> = state
                    .links()
                    .into_iter()
                    .filter(|l| !l.removed && (l.a == p.host || l.b == p.host))
                    .map(|l| ClusterCmd::RemoveLink { a: l.a, b: l.b })
                    .collect();
                cmds.push(ClusterCmd::RemoveMember {
                    host_id: p.host.clone(),
                });
                let link_name = format!("{LINK_TOKEN_PREFIX}{}", p.host);
                let now = now_ms();
                cmds.extend(
                    state
                        .tokens()
                        .into_values()
                        .filter(|t| t.revoked_at.is_none())
                        .filter(|t| {
                            t.name == link_name
                                || (t.issuer.as_deref() == Some(&p.host)
                                    && !t.name.starts_with(LINK_TOKEN_PREFIX))
                        })
                        .map(|mut t| {
                            t.revoked_at = Some(now);
                            ClusterCmd::PutToken(t)
                        }),
                );
                c.log.propose_all(cmds).await?;
                c.ctx
                    .auth
                    .revoke(&format!("{LINK_TOKEN_PREFIX}{}", p.host))
                    .await
                    .map_err(internal)?;
                c.ctx
                    .auth
                    .revoke_issued_by(&p.host)
                    .await
                    .map_err(internal)?;
                c.sync_tokens().await?;
                info(&c.log.state())
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.leave",
        MethodOpts::client("Leave the cluster and forget it on this host").permission(Permission::TunnelManage),
        move |_req, p: LeaveParams| {
            let c = cl.clone();
            async move {
                let state = c.log.state();
                info(&state)?;
                let others = state
                    .members()
                    .iter()
                    .any(|m| !m.removed && m.host_id != c.me());
                if state.is_live_member(c.me()) && others {
                    let me = Caller::Peer {
                        host: c.me().into(),
                    };
                    let mut told = Err(ApiError::unavailable("no member is reachable"));
                    for peer in state.neighbours(c.me()) {
                        let params = serde_json::json!({"host": c.me()});
                        told = c
                            .forward_call(&peer, me.clone(), "cluster.remove_host", params, 0)
                            .await
                            .map(|_| ());
                        if told.is_err() && removal_arrives(&c).await {
                            told = Ok(());
                        }
                        if told.is_ok() {
                            break;
                        }
                    }
                    if let Err(e) = told
                        && !p.force
                    {
                        return Err(ApiError::new(
                            &e.code,
                            format!("could not tell the cluster this host is leaving ({}); pass force to leave anyway", e.message),
                        ));
                    }
                }
                c.reset().await?;
                Ok(Done::ok())
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.get",
        MethodOpts::client("The cluster record: id, name, members, links, ntfy topic")
            .permission(Permission::DaemonRead),
        move |_req, _: Empty| {
            let c = cl.clone();
            async move { info(&c.log.state()) }
        },
    );

    let cl = c.clone();
    reg.method(
        "host.list",
        MethodOpts::agent("Hosts in this cluster with reachability and hops")
            .permission(Permission::DaemonRead)
            .mcp(),
        move |_req, _: Empty| {
            let c = cl.clone();
            async move { Ok::<Vec<HostStatus>, ApiError>(c.host_list()) }
        },
    );

    let cl = c.clone();
    reg.topic::<Empty, _, _>(
        "hosts",
        MethodOpts::client("Collection of hosts with reachability")
            .permission(Permission::DaemonRead),
        move |req| {
            let c = cl.clone();
            async move {
                let c2 = c.clone();
                let snapshot =
                    Box::pin(async move { serde_json::to_value(c2.host_list()).map_err(internal) });
                c.ctx
                    .changes
                    .subscribe("hosts", None, req.from, snapshot)
                    .await
            }
        },
    );
    reg.topic_events::<Vec<HostStatus>, paseo_core::protocol::CollectionChange<HostStatus>>(
        "hosts",
    );

    let cl = c.clone();
    reg.method(
        "cluster.rename",
        MethodOpts::client("Rename this host: its config, and its member record on every peer")
            .permission(Permission::TunnelManage),
        move |_req, p: RenameParams| {
            let c = cl.clone();
            async move {
                let name = clean_host_name(&p.name)?;
                let taken = c
                    .log
                    .state()
                    .members()
                    .iter()
                    .any(|m| !m.removed && m.host_id != c.me() && m.name == name);
                if taken {
                    return Err(ApiError::conflict(format!(
                        "another member is already named {name}"
                    )));
                }
                paseo_core::config::write_host_name(&c.ctx.config.home, &name).map_err(internal)?;
                c.set_my_name(name.clone());
                c.announce_name().await?;
                Ok(RenameResult { name })
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.sync",
        MethodOpts::internal("Link plumbing: merge flooded cluster entries"),
        move |req, p: SyncParams| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                let ours = c
                    .log
                    .state()
                    .cluster()
                    .ok_or_else(|| ApiError::not_found("this host is not in a cluster"))?;
                let foreign = p.entries.iter().any(|e| {
                matches!(&e.value, crate::state::EntryValue::Cluster { id, .. } if *id != ours.id)
            });
                if foreign {
                    return Err(ApiError::conflict("entries belong to another cluster"));
                }
                c.log
                    .merge_remote(p.entries, Some(peer.clone()))
                    .await
                    .map_err(internal)?;
                c.wake_link(&peer);
                let said = p.capabilities.iter().any(|c| c == ACCOUNTS_CAPABILITY);
                let entries = if p.full {
                    let older = !c.has_accounts(&peer, said);
                    c.log
                        .state()
                        .entries()
                        .filter(|e| !older || for_older_build(e))
                        .cloned()
                        .collect()
                } else {
                    vec![]
                };
                Ok(SyncResult {
                    entries,
                    capabilities: vec![ACCOUNTS_CAPABILITY.into()],
                })
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.link_state",
        MethodOpts::internal("Link plumbing: which neighbours each host is connected to"),
        move |req, p: LinkStateParams| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                c.merge_reports(p.reports, &peer);
                let reports = if p.full { c.reports() } else { vec![] };
                Ok(LinkStateResult { reports })
            }
        },
    );

    let cl = c.clone();
    reg.method(
        "cluster.forward",
        MethodOpts::internal("Link plumbing: one hop of a routed call"),
        move |req, p: ForwardParams| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                check_origin(&c, &peer, &p.caller, p.hops)?;
                let call = c.forward_call(&p.target, p.caller, &p.method, p.params, p.hops);
                paseo_core::origin::with_dispatch(
                    p.dispatch,
                    paseo_core::origin::scope(p.origin, call),
                )
                .await
            }
        },
    );

    let cl = c.clone();
    reg.topic::<ForwardSubParams, _, _>(
        "cluster.forward",
        MethodOpts::internal("Link plumbing: one hop of a routed subscription"),
        move |req| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                let p: ForwardSubParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                check_origin(&c, &peer, &p.caller, p.hops)?;
                c.forward_sub(&p.target, p.caller, &p.topic, p.params, req.from, p.hops)
                    .await
            }
        },
    );

    reg.capability(REVERSE_CAPABILITY);
    reg.capability(ACCOUNTS_CAPABILITY);
    let cl = c.clone();
    reg.method(
        "cluster.reverse.open",
        MethodOpts::internal(
            "Link plumbing: offer this connection for the callee's half of the link",
        ),
        move |req, _: Empty| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                let conn = req.conn.as_ref().ok_or_else(|| {
                    ApiError::bad_request("a reverse link needs a direct connection")
                })?;
                c.open_reverse(&peer, conn)
            }
        },
    );

    let cl = c.clone();
    reg.topic::<ReverseParams, _, _>(
        "cluster.reverse",
        MethodOpts::internal("Link plumbing: the callee's bytes on a reverse half"),
        move |req| {
            let c = cl.clone();
            async move {
                let peer = link_peer(&c, &req.caller)?;
                let p: ReverseParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                c.accept_reverse(&peer, &p.tunnel)
            }
        },
    );
}

#[derive(Deserialize, JsonSchema)]
struct ReverseParams {
    /// The tunnel `cluster.reverse.open` returned.
    tunnel: String,
}

/// Result of `et.session.create`: what `et-tunnel` needs to open a stream to
/// this daemon. Unused, it expires after a minute.
#[derive(Serialize, Deserialize, JsonSchema)]
pub struct EtSession {
    pub id: String,
    /// 32 alphanumeric characters; their ASCII bytes are the session key.
    pub passkey: String,
    /// The port the embedded ET server listens on.
    pub port: u16,
}

#[cfg(all(feature = "et", unix))]
fn et_session_create(ctx: &paseo_core::Ctx, caller: &Caller) -> ApiResult<EtSession> {
    use crate::et_server::{CreateError, EtServer};
    let server = ctx.services.get::<EtServer>().ok_or_else(|| {
        ApiError::unavailable(
            "the embedded ET server is off: `[server] et_listen` is `off`, or its port is taken",
        )
    })?;
    match server.create_session_for(caller.grant_account().map(str::to_owned)) {
        Ok(c) => Ok(EtSession {
            id: c.id,
            passkey: c.passkey,
            port: server.port(),
        }),
        Err(e @ CreateError::TooManyPending) => Err(ApiError::limit_exceeded(e.to_string())),
        Err(e @ CreateError::Stopped) => Err(ApiError::unavailable(e.to_string())),
    }
}

#[cfg(not(all(feature = "et", unix)))]
fn et_session_create(_: &paseo_core::Ctx, _: &Caller) -> ApiResult<EtSession> {
    Err(ApiError::unsupported(
        "this daemon is built without the embedded ET server (feature `et`)",
    ))
}
