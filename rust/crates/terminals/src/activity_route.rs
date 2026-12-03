//! `POST /api/terminal-activity`: where agent hooks report (see [`agent_hooks`]).
//!
//! The route sits outside the daemon's token auth, as the TS daemon's: a
//! hook has no daemon token. What it has is the terminal's activity token,
//! which only the terminal's processes see. Callers must be on loopback and
//! must not be a browser (no `Origin`). Every refusal is the same 403, so
//! the route does not tell which terminals exist.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use paseo_core::server::Peer;
use serde::Deserialize;

use crate::agent_hooks::{ACTIVITY_PATH, HookState};
use crate::manager::Manager;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    terminal_id: String,
    token: String,
    state: HookState,
}

pub fn router(m: Arc<Manager>) -> axum::Router {
    axum::Router::new()
        .route(ACTIVITY_PATH, post(report))
        .with_state(m)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "error": message }))).into_response()
}

async fn report(
    State(m): State<Arc<Manager>>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let loopback =
        peer.is_some_and(|Extension(ConnectInfo(p))| p.addr.ip().to_canonical().is_loopback());
    if !loopback || headers.contains_key(header::ORIGIN) {
        return error(StatusCode::FORBIDDEN, "Forbidden");
    }
    let Ok(r) = serde_json::from_slice::<Report>(&body) else {
        return error(StatusCode::BAD_REQUEST, "Invalid body");
    };
    let Some(term) = m.hook_target(&r.terminal_id, &r.token) else {
        tracing::debug!(terminal_id = %r.terminal_id, "terminal activity report refused");
        return error(StatusCode::FORBIDDEN, "Forbidden");
    };
    match m.report_hook(&term, r.state).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::warn!(terminal_id = %term.id, "terminal activity report: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
        }
    }
}
