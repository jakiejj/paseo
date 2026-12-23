//! Pairing offer for the relay route: the encoding half of
//! `packages/protocol/src/connection-offer-wire.ts` (`buildConnectionOffer`,
//! `encodeConnectionOffer`) for a `ConnectionOfferV2`, plus the `runtime` tag that
//! tells the RS app to accept it. The daemon only mints offers; parsing is the app's job.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

/// Scheme and path of the RS pairing link. The fragment carries the offer.
const PAIR_URL_PREFIX: &str = "paseo-rs://pair#offer=";

/// The relay route to this daemon, as an app pairs with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    /// Always 2: the TS parser rejects any other version without a relay routeId.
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
    /// `endpoint` is the relay's `host:port`, as in `RelayConfig`. An empty `invite`
    /// is dropped, as `buildConnectionOffer` drops it.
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

    /// `paseo-rs://pair#offer=<base64url JSON>`, base64url without padding, as
    /// `encodeConnectionOffer` writes it.
    pub fn to_url(&self) -> String {
        // The fields are strings, bools and unit enums: serialization cannot fail.
        let json = serde_json::to_string(self).expect("offer fields always serialize");
        format!(
            "{PAIR_URL_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json.as_bytes())
        )
    }
}
