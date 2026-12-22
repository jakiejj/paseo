//! Stateless dynamic registration and validation of OAuth authorization requests.
use super::*;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use url::form_urlencoded;

#[derive(Serialize, Deserialize)]
struct Client {
    v: u8,
    n: String,
    r: Vec<String>,
}

fn signature(key: &[u8], body: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(b"client-id.");
    mac.update(body.as_bytes());
    mac
}

fn client(key: &[u8], id: &str) -> Option<Client> {
    if id.len() > 8192 {
        return None;
    }
    let (body, sig) = id.split_once('.')?;
    signature(key, body)
        .verify_slice(&B64.decode(sig).ok()?)
        .ok()?;
    let c: Client = serde_json::from_slice(&B64.decode(body).ok()?).ok()?;
    (c.v == 1).then_some(c)
}

fn redirect_uri(raw: &str) -> Option<Url> {
    if raw.len() > 512 || raw.contains('#') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let secure =
        url.scheme() == "https" || (url.scheme() == "http" && LOOPBACK.contains(&url.host_str()?));
    (secure && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn matches_redirect(registered: &str, presented: &Url) -> bool {
    let Some(mut uri) = redirect_uri(registered) else {
        return false;
    };
    // RFC 8252 permits an ephemeral port on a loopback http callback.
    if uri.scheme() == "http" {
        let _ = uri.set_port(presented.port());
    }
    uri == *presented
}

pub(super) fn register(key: &[u8], body: &[u8]) -> Response {
    let invalid = || {
        error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Expected JSON client metadata.",
        )
    };
    let Ok(Value::Object(meta)) = serde_json::from_slice(body) else {
        return invalid();
    };
    let name = match meta.get("client_name") {
        Some(Value::String(s)) if s.contains('\0') => return invalid(),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim(),
        Some(Value::String(_)) | None => "MCP client",
        _ => return invalid(),
    };
    let uris = meta.get("redirect_uris").and_then(Value::as_array);
    let Some(uris) = uris.filter(|urls| (1..=10).contains(&urls.len())) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Register between 1 and 10 redirect URIs.",
        );
    };
    let mut r = vec![];
    for uri in uris {
        let Some(s) = uri.as_str() else {
            return invalid();
        };
        if redirect_uri(s).is_none() {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "Use HTTPS or loopback HTTP without credentials or fragments.",
            );
        }
        r.push(s.to_owned());
    }
    let c = Client {
        v: 1,
        n: String::from_utf16_lossy(&name.encode_utf16().take(100).collect::<Vec<_>>()),
        r,
    };
    let body = B64.encode(serde_json::to_vec(&c).expect("serializable metadata"));
    let id = format!(
        "{body}.{}",
        B64.encode(signature(key, &body).finalize().into_bytes())
    );
    if id.len() > 8192 {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Redirect URIs too long.",
        );
    }
    (StatusCode::CREATED, Json(json!({"client_id":id,"client_name":c.n,"redirect_uris":c.r,
        "token_endpoint_auth_method":"none","grant_types":["authorization_code"],"response_types":["code"]}))).into_response()
}

pub(super) struct Params(Vec<(String, String)>);
impl Params {
    pub fn parse(bytes: &[u8]) -> Self {
        Self(form_urlencoded::parse(bytes).into_owned().collect())
    }
    pub fn one(&self, name: &str) -> Option<&str> {
        let mut values = self.0.iter().filter(|(k, _)| k == name);
        let value = values.next()?;
        values.next().is_none().then_some(&value.1)
    }
    fn resource_matches(&self, issuer: &str) -> bool {
        let mut values = self.0.iter().filter(|(k, _)| k == "resource");
        let Some((_, raw)) = values.next() else {
            return true;
        };
        values.next().is_none()
            && !raw.contains('#')
            && Url::parse(raw).is_ok_and(|url| {
                format!(
                    "{}{}",
                    url.origin().ascii_serialization(),
                    url.path().trim_end_matches('/')
                ) == format!("{issuer}/mcp")
            })
    }
}

#[derive(PartialEq)]
pub(super) struct Request {
    pub name: String,
    pub issuer: String,
    id: String,
    challenge: String,
    redirect: String,
    url: Url,
    state: Option<String>,
}

impl Request {
    pub fn host(&self) -> &str {
        &self.url[url::Position::BeforeHost..url::Position::AfterPort]
    }
    pub fn query(&self) -> String {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("response_type", "code")
            .append_pair("client_id", &self.id)
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("code_challenge", &self.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &format!("{}/mcp", self.issuer));
        if let Some(s) = &self.state {
            form.append_pair("state", s);
        }
        form.finish()
    }
    pub fn callback(&self, result: Result<&str, (&str, &str)>) -> Response {
        let mut url = self.url.clone();
        url.set_query(None);
        {
            let mut q = url.query_pairs_mut();
            q.extend_pairs(self.url.query_pairs().filter(|(k, _)| {
                !matches!(
                    k.as_ref(),
                    "code" | "error" | "error_description" | "iss" | "state"
                )
            }));
            match result {
                Ok(code) => q.append_pair("code", code),
                Err((kind, detail)) => q
                    .append_pair("error", kind)
                    .append_pair("error_description", detail),
            };
            q.append_pair("iss", &self.issuer);
            if let Some(s) = &self.state {
                q.append_pair("state", s);
            }
        }
        redirect(url.as_str())
    }
    pub fn verify(&self, issuer: &str, form: &Params) -> bool {
        let verifier = form.one("code_verifier").unwrap_or_default();
        self.issuer == issuer
            && form.resource_matches(issuer)
            && form.one("client_id") == Some(&self.id)
            && form.one("redirect_uri") == Some(&self.redirect)
            && (43..=128).contains(&verifier.len())
            && verifier
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c))
            && bool::from(
                B64.encode(Sha256::digest(verifier))
                    .as_bytes()
                    .ct_eq(self.challenge.as_bytes()),
            )
    }
}

pub(super) fn authorize(key: &[u8], issuer: &str, p: &Params) -> Result<Request, Box<Response>> {
    let id = p.one("client_id").unwrap_or_default();
    let Some(c) = client(key, id) else {
        return Err(Box::new(page(
            StatusCode::BAD_REQUEST,
            "Unknown app. Start sign-in again.",
            false,
        )));
    };
    let raw = p.one("redirect_uri").unwrap_or_default();
    let Some(url) = redirect_uri(raw).filter(|url| c.r.iter().any(|r| matches_redirect(r, url)))
    else {
        return Err(Box::new(page(
            StatusCode::BAD_REQUEST,
            "The app did not register this callback.",
            false,
        )));
    };
    let req = Request {
        name: c.n,
        issuer: issuer.into(),
        id: id.into(),
        challenge: p.one("code_challenge").unwrap_or_default().into(),
        redirect: raw.into(),
        url,
        state: p.one("state").map(String::from),
    };
    let fail = |kind, detail| Err(Box::new(req.callback(Err((kind, detail)))));
    if p.one("response_type") != Some("code") {
        return fail(
            "unsupported_response_type",
            "Only response_type=code is supported.",
        );
    }
    if p.one("code_challenge_method") != Some("S256")
        || req.challenge.len() != 43
        || !req
            .challenge
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        return fail(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required.",
        );
    }
    if !p.resource_matches(issuer) {
        return fail("invalid_target", "Send one matching MCP resource.");
    }
    Ok(req)
}

pub(super) fn check_exchange(key: &[u8], p: &Params) -> Result<(), Box<Response>> {
    if p.one("grant_type") != Some("authorization_code") {
        return Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Only authorization_code is supported.",
        )));
    }
    if ["code", "redirect_uri", "client_id", "code_verifier"]
        .iter()
        .any(|k| p.one(k).is_none_or(str::is_empty))
    {
        return Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Provide code, redirect_uri, client_id and code_verifier.",
        )));
    }
    if client(key, p.one("client_id").unwrap_or_default()).is_none() {
        return Err(Box::new(error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Unknown client.",
        )));
    }
    Ok(())
}
