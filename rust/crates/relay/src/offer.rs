use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

const PAIR_URL_PREFIX: &str = "paseo-rs://pair#offer=";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    v: u8,
    server_id: String,
    daemon_public_key_b64: String,
    relay: OfferRelay,
    minimum_security_mode: SecurityMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    invite: Option<String>,
    runtime: Runtime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct OfferRelay {
    endpoint: String,
    use_tls: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum SecurityMode {
    Protected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Runtime {
    Rs,
}

impl Offer {
    pub fn new(
        server_id: &str,
        daemon_public_key_b64: &str,
        endpoint: &str,
        use_tls: bool,
        invite: Option<&str>,
    ) -> Self {
        Self {
            v: 2,
            server_id: server_id.to_owned(),
            daemon_public_key_b64: daemon_public_key_b64.to_owned(),
            relay: OfferRelay {
                endpoint: endpoint.to_owned(),
                use_tls,
            },
            minimum_security_mode: SecurityMode::Protected,
            invite: invite.filter(|value| !value.is_empty()).map(str::to_owned),
            runtime: Runtime::Rs,
        }
    }

    pub fn to_url(&self) -> String {
        let json = serde_json::to_string(self).expect("offer fields always serialize");
        format!(
            "{PAIR_URL_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json.as_bytes())
        )
    }
}
