use super::{database_error, grantor, invalid, permissions, principal};
use paseo_core::{
    ApiError, ApiResult, Ctx, Permission, PermissionSet, auth::OWNER_ACCOUNT, internal,
    registry::Caller,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Host, Url};

#[derive(Serialize, Deserialize)]
pub(super) struct Settings {
    enabled: bool,
    public_url: Option<String>,
    bearer: bool,
    oauth: bool,
    defaults: Vec<Permission>,
    issuer: String,
}

impl Settings {
    pub(super) fn accepts(&self, kind: &str) -> bool {
        self.enabled
            && match kind {
                "token" => self.bearer,
                "oauth" => self.oauth,
                _ => false,
            }
    }
    fn open(&self) -> bool {
        self.enabled && !self.bearer && !self.oauth
    }
    fn patch(
        &mut self,
        caller: &Caller,
        id: String,
        held: PermissionSet,
        p: &Value,
    ) -> ApiResult<()> {
        let was_open = self.open();
        let old_url = self.public_url.clone();
        if ["enabled", "publicUrl", "tunnelProviderId"]
            .iter()
            .any(|k| p.get(*k).is_some())
            && !held.contains(Permission::TunnelManage)
        {
            return Err(ApiError::forbidden(
                "Changing MCP network settings requires tunnel.manage",
            ));
        }
        if !p["tunnelProviderId"].is_null() {
            return Err(ApiError::unsupported("MCP tunnels are unavailable"));
        }
        if let Some(v) = p.get("enabled") {
            self.enabled = boolean(v)?
        }
        if let Some(v) = p.get("publicUrl") {
            self.public_url = if v.is_null() { None } else { Some(origin(v)?) }
        }
        if let Some(auth) = p.get("auth") {
            if !held.contains(Permission::AccessManage) {
                return Err(ApiError::forbidden(
                    "Changing MCP authentication requires access.manage",
                ));
            }
            if !auth.is_object() {
                return Err(ApiError::bad_request("Invalid MCP authentication settings"));
            }
            if let Some(v) = auth.get("bearerTokens") {
                self.bearer = boolean(v)?
            }
            if let Some(v) = auth.get("oauth") {
                self.oauth = boolean(v)?
            }
            if let Some(v) = auth.get("defaultPermissions") {
                let grants = permissions(caller, v)?;
                if !held.contains_all(grants) {
                    return Err(ApiError::forbidden("Insufficient default permissions"));
                }
                self.defaults = grants.iter().collect();
                self.issuer = id;
            }
        }
        if self.open()
            && (!was_open || (self.public_url.is_some() && old_url != self.public_url))
            && !held.contains_all(PermissionSet::of(&self.defaults))
        {
            return Err(ApiError::forbidden(
                "Cannot expose permissions you do not hold",
            ));
        }
        Ok(())
    }
}

fn boolean(v: &Value) -> ApiResult<bool> {
    v.as_bool()
        .ok_or_else(|| ApiError::bad_request("Expected a boolean"))
}
fn origin(v: &Value) -> ApiResult<String> {
    let error = || ApiError::bad_request("Use an HTTPS origin or HTTP on loopback, without a path");
    let u = Url::parse(
        v.as_str()
            .filter(|s| s.len() <= 2048)
            .ok_or_else(error)?
            .trim(),
    )
    .map_err(|_| error())?;
    let local = match u.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !(u.scheme() == "https" || u.scheme() == "http" && local)
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path() != "/"
    {
        return Err(error());
    }
    Ok(u.origin().ascii_serialization())
}

pub(super) fn read(c: &Connection) -> anyhow::Result<Settings> {
    let saved: Option<String> = c
        .query_row(
            "SELECT settings FROM mcp_server_config WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match saved {
        Some(s) => {
            let mut settings: Settings = serde_json::from_str(&s)?;
            settings.public_url = settings
                .public_url
                .and_then(|s| origin(&Value::String(s)).ok());
            Ok(settings)
        }
        None => Ok(Settings {
            enabled: false,
            public_url: None,
            bearer: true,
            oauth: false,
            defaults: vec![],
            issuer: OWNER_ACCOUNT.into(),
        }),
    }
}

pub(crate) async fn configure(ctx: &Ctx, caller: &Caller, p: Value) -> ApiResult<Value> {
    let (id, held) = grantor(ctx, caller).await?;
    let caller = caller.clone();
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            let mut settings = read(&tx)?;
            settings.patch(&caller, id, held, &p)?;
            tx.execute(
                "INSERT OR REPLACE INTO mcp_server_config(id,settings) VALUES(1,?)",
                [serde_json::to_string(&settings)?],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(database_error)?;
    status(ctx).await
}

pub(crate) async fn anonymous(ctx: &Ctx) -> ApiResult<Caller> {
    let settings = ctx.db.call(|c| read(c)).await.map_err(internal)?;
    if !settings.open() {
        return Err(invalid());
    }
    principal(
        ctx,
        "anonymous",
        settings.issuer,
        PermissionSet::of(&settings.defaults),
    )
    .await
}

pub(crate) async fn status(ctx: &Ctx) -> ApiResult<Value> {
    let s = ctx.db.call(|c| read(c)).await.map_err(internal)?;
    let mut urls = Vec::new();
    if s.enabled {
        if let Some(u) = &s.public_url {
            urls.push(format!("{u}/mcp"))
        }
        let server = &ctx.config.server;
        let scheme = if server.https { "https" } else { "http" };
        let mut add = |addr: &str| {
            let url = format!("{scheme}://{addr}/mcp");
            if !urls.contains(&url) {
                urls.push(url)
            }
        };
        for addr in server.listen.addrs() {
            if let Ok(socket) = addr.parse::<std::net::SocketAddr>()
                && socket.ip().is_unspecified()
            {
                for interface in if_addrs::get_if_addrs().unwrap_or_default() {
                    let ip = interface.ip();
                    if ip.is_ipv4() == socket.is_ipv4()
                        && !ip.is_loopback()
                        && !matches!(ip,std::net::IpAddr::V6(v) if v.is_unicast_link_local())
                    {
                        add(&std::net::SocketAddr::new(ip, socket.port()).to_string())
                    }
                }
                let host = if socket.is_ipv4() {
                    "127.0.0.1"
                } else {
                    "[::1]"
                };
                add(&format!("{host}:{}", socket.port()))
            } else {
                add(addr)
            }
        }
    }
    Ok(
        json!({"enabled":s.enabled,"tunnel":null,"publicUrl":s.public_url,"mcpUrls":urls,
 "auth":{"bearerTokens":s.bearer,"oauth":s.oauth,"defaultPermissions":s.defaults}}),
    )
}
