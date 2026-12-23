//! The Codex CLI login store (`auth.json`) and the account identity derived from it. Read-only:
//! the store is never written and tokens are never refreshed, matching the TS plugin.

use std::path::Path;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// The account input, `{route: {store, ...}}`. Field order matters: the fallback account key
/// hashes `JSON.stringify(route)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub route: Route,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "store",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Route {
    Codex {
        path: String,
    },
    /// A login only Codex can read, located by the launch that reported it.
    CodexAppServer {
        launch: String,
        account_key: String,
    },
}

impl Input {
    pub fn codex(path: String) -> Self {
        Self {
            route: Route::Codex { path },
        }
    }

    /// The TS `inputSchema`, restricted to the stores this port reads.
    pub fn parse(value: &Value) -> Result<Self, String> {
        // OpenCode (file and database), Pi and OMP stores are deferred past v1.
        if let Some(store @ ("opencode" | "opencode-db" | "pi" | "omp")) =
            value.pointer("/route/store").and_then(Value::as_str)
        {
            return Err(format!("The {store} login store is not supported yet"));
        }
        let input: Self =
            serde_json::from_value(value.clone()).map_err(|e| format!("Invalid input: {e}"))?;
        let empty = match &input.route {
            Route::Codex { path } => path.is_empty(),
            Route::CodexAppServer {
                launch,
                account_key,
            } => launch.is_empty() || account_key.is_empty(),
        };
        if empty {
            return Err("Invalid input: a route field is empty".into());
        }
        Ok(input)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub token: String,
    pub account_id: Option<String>,
    pub id_token: Option<String>,
}

/// `readAuth` for the `codex` store: `{tokens: {access_token, account_id?, id_token?}}`. Any
/// read, JSON or shape failure is "no login".
pub async fn read_auth(path: &Path) -> Option<Auth> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    parse_auth(&serde_json::from_str(&text).ok()?)
}

fn parse_auth(value: &Value) -> Option<Auth> {
    let root = value.as_object()?;
    let tokens = root.get("tokens")?.as_object()?;
    // zod rejects the whole file when a present field has the wrong type, `null` included.
    let field = |name: &str| -> Result<Option<String>, ()> {
        match tokens.get(name) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        }
    };
    let token = field("access_token").ok()?;
    let account_id = field("account_id").ok()?;
    let id_token = field("id_token").ok()?;
    let token = token.filter(|t| !t.is_empty())?;
    Some(Auth {
        token,
        account_id,
        id_token,
    })
}

/// `hashAccountKey`: sha256 hex.
pub fn hash_account_key(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// JWT claims are decoded locally; no token or email becomes an account key.
fn jwt_claims(token: Option<&str>) -> Option<Map<String, Value>> {
    let payload = token?.split('.').nth(1).filter(|p| !p.is_empty())?;
    // Node's base64url decoder takes either alphabet, ignores padding and stray characters, and
    // drops a dangling final character.
    let mut cleaned: String = payload
        .chars()
        .filter_map(|c| match c {
            '+' => Some('-'),
            '/' => Some('_'),
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect();
    if cleaned.len() % 4 == 1 {
        cleaned.pop();
    }
    let engine = GeneralPurpose::new(
        &alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let bytes = engine.decode(cleaned).ok()?;
    match serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()? {
        Value::Object(claims) => Some(claims),
        _ => None,
    }
}

fn claim_object<'a>(
    claims: Option<&'a Map<String, Value>>,
    name: &str,
) -> Option<&'a Map<String, Value>> {
    claims?.get(name)?.as_object()
}

fn claim_string(claims: Option<&Map<String, Value>>, name: &str) -> Option<String> {
    claims?
        .get(name)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `accountIdentity`: the account key and an email label.
pub fn account_identity(auth: &Auth, input: &Input) -> (String, Option<String>) {
    let access = jwt_claims(Some(&auth.token));
    let id = jwt_claims(auth.id_token.as_deref());
    let access = access.as_ref();
    let id = id.as_ref();
    let access_auth = claim_object(access, "https://api.openai.com/auth");
    let id_auth = claim_object(id, "https://api.openai.com/auth");
    // `??`: an empty `account_id` is still the key, unlike an empty claim.
    let key = auth
        .account_id
        .clone()
        .or_else(|| claim_string(access_auth, "chatgpt_account_id"))
        .or_else(|| claim_string(access, "chatgpt_account_id"))
        .or_else(|| claim_string(id_auth, "chatgpt_account_id"));
    let label = claim_string(
        claim_object(access, "https://api.openai.com/profile"),
        "email",
    )
    .or_else(|| claim_string(access, "email"))
    .or_else(|| claim_string(claim_object(id, "https://api.openai.com/profile"), "email"))
    .or_else(|| claim_string(id, "email"));
    let key = key.unwrap_or_else(|| {
        hash_account_key(&serde_json::to_string(&input.route).unwrap_or_default())
    });
    (key, label)
}
